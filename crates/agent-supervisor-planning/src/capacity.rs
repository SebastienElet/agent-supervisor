use super::{Candidate, CandidateKind, PlanPolicy, PlanSnapshot, Workload};
use agent_supervisor_domain::RepositoryId;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub struct Capacity {
    pub active: usize,
    pub tasks: BTreeSet<String>,
    pub per_repo: BTreeMap<RepositoryId, usize>,
    pub per_work: BTreeMap<String, usize>,
    pub manual_overflow: bool,
    pub launches: BTreeSet<String>,
}

impl Capacity {
    pub fn read<P>(snapshot: &PlanSnapshot<P>, policy: &PlanPolicy) -> Self {
        let mut capacity = Self::default();
        let mut work: BTreeMap<String, Workload> = BTreeMap::new();
        for item in &snapshot.workload {
            let entry = work
                .entry(item.work_id.clone())
                .or_insert_with(|| Workload {
                    work_id: item.work_id.clone(),
                    repository: item
                        .repository
                        .clone()
                        .or_else(|| policy.linear_target(&item.work_id).cloned()),
                    active_slots: 0,
                    manual_slots: 0,
                });
            entry.active_slots = entry.active_slots.saturating_add(item.active_slots);
            entry.manual_slots = entry.manual_slots.saturating_add(item.manual_slots);
        }
        let mut manual_total: usize = 0;
        let mut manual_repos: BTreeMap<RepositoryId, usize> = BTreeMap::new();
        let mut manual_tasks: usize = 0;
        for item in work.values() {
            capacity.tasks.insert(item.work_id.clone());
            capacity.active = capacity.active.saturating_add(item.active_slots);
            capacity
                .per_work
                .insert(item.work_id.clone(), item.active_slots);
            manual_total = manual_total.saturating_add(item.manual_slots);
            manual_tasks = manual_tasks.saturating_add(usize::from(item.manual_slots > 0));
            if let Some(repo) = &item.repository {
                let active = capacity.per_repo.entry(repo.clone()).or_default();
                *active = active.saturating_add(item.active_slots);
                let manual = manual_repos.entry(repo.clone()).or_default();
                *manual = manual.saturating_add(item.manual_slots);
            }
        }
        capacity.manual_overflow = manual_total > policy.caps.active_agents
            || manual_tasks > policy.caps.open_tasks
            || manual_repos
                .iter()
                .any(|(repo, count)| *count > repo_cap(policy, repo));
        capacity
    }

    pub fn select(&mut self, candidate: &Candidate) {
        if candidate.kind == CandidateKind::Cleanup {
            return;
        }
        let Some(repository) = &candidate.repository else {
            return;
        };
        if self
            .per_work
            .get(&candidate.work_id)
            .copied()
            .unwrap_or_default()
            == 0
        {
            self.active = self.active.saturating_add(1);
            *self.per_repo.entry(repository.clone()).or_default() += 1;
            self.per_work.insert(candidate.work_id.clone(), 1);
        }
        self.tasks.insert(candidate.work_id.clone());
        self.launches.insert(candidate.work_id.clone());
    }
}

pub fn repo_cap(policy: &PlanPolicy, repo: &RepositoryId) -> usize {
    policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.active_cap)
        .unwrap_or(policy.caps.active_per_repo)
}
