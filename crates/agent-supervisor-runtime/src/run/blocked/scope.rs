use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
};

use agent_supervisor_domain::{AdapterResult, RepositoryId, Tracker};
use agent_supervisor_process::herdr::{ActiveWorktree, AgentSnapshot, HerdrId};
use agent_supervisor_store::planning::Execution;

use crate::{plan::PlanPolicy, run::AdapterSource};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlockedScope {
    pub repositories: BTreeSet<RepositoryId>,
    pub worktrees: BTreeSet<PathBuf>,
}

impl BlockedScope {
    #[must_use]
    pub fn from_repositories(repositories: impl IntoIterator<Item = RepositoryId>) -> Self {
        Self {
            repositories: repositories.into_iter().collect(),
            worktrees: BTreeSet::new(),
        }
    }

    pub fn extend_from(&mut self, other: &Self) {
        self.repositories.extend(other.repositories.iter().cloned());
        self.worktrees.extend(other.worktrees.iter().cloned());
    }

    pub(in crate::run) fn resolve(
        explicit: Option<&Self>,
        adapters: &[&dyn AdapterSource],
        adapter_results: &[AdapterResult],
        policy: &PlanPolicy,
    ) -> Self {
        let mut scope = explicit.cloned().unwrap_or_default();
        for adapter in adapters {
            scope.repositories.extend(adapter.configured_repositories());
        }
        for result in adapter_results {
            for pr in result.pull_requests() {
                scope.repositories.insert(pr.repository().clone());
            }
            for ticket in result.tickets() {
                if ticket.tracker() == Tracker::GithubIssues
                    && let Some(repo) = parse_issue_repository(ticket.key().as_str())
                {
                    scope.repositories.insert(repo);
                }
            }
        }
        scope
            .repositories
            .extend(policy.repositories.keys().cloned());
        scope
            .repositories
            .extend(policy.workflow_resolutions.keys().cloned());
        for targets in policy.linear_targets.values() {
            scope.repositories.extend(targets.iter().cloned());
        }
        scope
    }

    #[must_use]
    pub fn contains_repository(&self, repository: &RepositoryId) -> bool {
        self.repositories.iter().any(|configured| {
            configured
                .as_str()
                .eq_ignore_ascii_case(repository.as_str())
        })
    }

    #[must_use]
    pub fn matches_herdr_agent(
        &self,
        agent: &AgentSnapshot,
        worktrees: &[ActiveWorktree],
        executions: &BTreeMap<String, Execution>,
    ) -> bool {
        if self.repositories.is_empty() && self.worktrees.is_empty() {
            return false;
        }
        let worktree = worktrees
            .iter()
            .find(|entry| entry.workspace_id == *agent.workspace_id());

        if let Some(repository) = resolve_agent_repository(agent, worktree, executions) {
            return self.contains_repository(&repository);
        }

        worktree.is_some_and(|entry| self.matches_worktree_paths(entry))
    }

    #[must_use]
    pub fn matching_terminals(
        &self,
        agents: &[AgentSnapshot],
        worktrees: &[ActiveWorktree],
        executions: &BTreeMap<String, Execution>,
    ) -> BTreeSet<HerdrId> {
        agents
            .iter()
            .filter(|agent| {
                agent.agent().is_some() && self.matches_herdr_agent(agent, worktrees, executions)
            })
            .map(|agent| agent.terminal_id().clone())
            .collect()
    }

    fn matches_worktree_paths(&self, worktree: &ActiveWorktree) -> bool {
        if self.worktrees.is_empty() {
            return false;
        }
        let configured_paths: Vec<PathBuf> = self
            .worktrees
            .iter()
            .filter_map(|path| normalize_match_path(path))
            .collect();
        if configured_paths.is_empty() {
            return false;
        }
        let candidates = [
            Some(worktree.checkout_path.as_path()),
            worktree.repo_root.as_deref(),
        ];
        candidates
            .into_iter()
            .flatten()
            .filter_map(normalize_match_path)
            .any(|candidate| {
                configured_paths
                    .iter()
                    .any(|configured| candidate.starts_with(configured))
            })
    }
}

pub fn resolve_agent_repository(
    agent: &AgentSnapshot,
    worktree: Option<&ActiveWorktree>,
    executions: &BTreeMap<String, Execution>,
) -> Option<RepositoryId> {
    agent
        .repository()
        .cloned()
        .or_else(|| worktree.and_then(|entry| entry.repository.clone()))
        .or_else(|| {
            agent
                .issue_key()
                .and_then(|key| parse_issue_repository(key.as_str()))
        })
        .or_else(|| {
            worktree
                .and_then(|entry| entry.issue_key.as_ref())
                .and_then(|key| parse_issue_repository(key.as_str()))
        })
        .or_else(|| {
            executions
                .iter()
                .find(|(_, execution)| execution.terminal_id == agent.terminal_id().as_str())
                .and_then(|(work_id, _)| parse_work_repository(work_id))
        })
}

pub fn parse_issue_repository(key: &str) -> Option<RepositoryId> {
    let (repo, _) = key.rsplit_once('#')?;
    if repo.split('/').count() != 2 {
        return None;
    }
    RepositoryId::parse(repo).ok()
}

pub fn parse_work_repository(work_id: &str) -> Option<RepositoryId> {
    if let Some(rest) = work_id.strip_prefix("pr:") {
        let (_, repo_and_num) = rest.split_once(':')?;
        return parse_issue_repository(repo_and_num);
    }
    parse_issue_repository(work_id)
}

fn normalize_match_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return has_normal_component(&canonical).then_some(canonical);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        if !matches!(component, Component::CurDir) {
            clean.push(component.as_os_str());
        }
    }
    let resolved = canonicalize_existing_ancestor(&clean);
    has_normal_component(&resolved).then_some(resolved)
}

fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canonical_parent) = fs::canonicalize(parent) {
            let mut resolved = canonical_parent;
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        current = parent;
    }
    path.to_path_buf()
}

fn has_normal_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(_)))
}
