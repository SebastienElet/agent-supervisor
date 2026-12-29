use super::{Candidate, CandidateKind, PlanPolicy, PlanSnapshot};
use agent_supervisor_domain::RepositoryId;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(crate) struct Capacity {
    pub(crate) active: usize,
    pub(crate) manual: usize,
    pub(crate) tasks: BTreeSet<String>,
    pub(crate) per_repo: BTreeMap<RepositoryId, usize>,
    pub(crate) per_work: BTreeMap<String, usize>,
    pub(crate) per_pool: BTreeMap<String, usize>,
    pub(crate) work_pools: BTreeMap<String, String>,
    pub(crate) probe_selected: BTreeSet<String>,
    pub(crate) launches: BTreeSet<String>,
}

struct WorkEntry {
    repository: Option<RepositoryId>,
    active_slots: usize,
    manual_slots: usize,
    open_task: bool,
    provider_pool: Option<String>,
}

impl Capacity {
    pub(crate) fn read<P>(snapshot: &PlanSnapshot<P>, policy: &PlanPolicy) -> Self {
        let mut capacity = Self::default();
        let mut work: BTreeMap<String, WorkEntry> = BTreeMap::new();
        for item in &snapshot.workload {
            let resolved_repo = item
                .repository
                .clone()
                .or_else(|| policy.linear_target(&item.work_id).cloned());
            let entry = work
                .entry(item.work_id.clone())
                .or_insert_with(|| WorkEntry {
                    repository: resolved_repo.clone(),
                    active_slots: 0,
                    manual_slots: 0,
                    open_task: false,
                    provider_pool: None,
                });
            if entry.repository.is_none() {
                entry.repository = resolved_repo;
            }
            if entry.provider_pool.is_none() && item.active_slots > 0 {
                entry.provider_pool.clone_from(&item.provider_pool);
            }
            let manual_only = item.active_slots == 0 && item.manual_slots > 0;
            entry.active_slots = entry.active_slots.max(item.active_slots);
            entry.manual_slots = entry.manual_slots.saturating_add(item.manual_slots);
            entry.open_task |= !manual_only;
        }
        for (work_id, item) in &work {
            capacity.manual = capacity.manual.saturating_add(item.manual_slots);
            if item.open_task {
                capacity.tasks.insert(work_id.clone());
            }
            if item.active_slots > 0 {
                capacity.active = capacity.active.saturating_add(item.active_slots);
                capacity.per_work.insert(work_id.clone(), item.active_slots);
                if let Some(repo) = &item.repository {
                    let active = capacity.per_repo.entry(repo.clone()).or_default();
                    *active = active.saturating_add(item.active_slots);
                }
                if let Some(pool) = &item.provider_pool {
                    let used = capacity.per_pool.entry(pool.clone()).or_default();
                    *used = used.saturating_add(item.active_slots);
                    capacity.work_pools.insert(work_id.clone(), pool.clone());
                }
            }
        }
        capacity
    }

    pub(crate) fn select(
        &mut self,
        candidate: &Candidate,
        provider_pool: Option<&str>,
        is_probe: bool,
    ) {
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
            if let Some(pool) = provider_pool {
                *self.per_pool.entry(pool.to_owned()).or_default() += 1;
                self.work_pools
                    .insert(candidate.work_id.clone(), pool.to_owned());
            }
        } else if let Some(pool) = provider_pool
            && self.work_pools.get(&candidate.work_id).map(String::as_str) != Some(pool)
        {
            *self.per_pool.entry(pool.to_owned()).or_default() += 1;
            self.work_pools
                .insert(candidate.work_id.clone(), pool.to_owned());
        }
        if is_probe && let Some(pool) = provider_pool {
            self.probe_selected.insert(pool.to_owned());
        }
        self.tasks.insert(candidate.work_id.clone());
        self.launches.insert(candidate.work_id.clone());
    }
}

pub(crate) fn repo_cap(policy: &PlanPolicy, repo: &RepositoryId) -> usize {
    policy
        .repositories
        .get(repo)
        .and_then(|rule| rule.active_cap)
        .unwrap_or(policy.caps.active_per_repo)
}
