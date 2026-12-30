use super::{
    AdapterSource, BlockedConfig, BlockedScope, DegradedScopes, HerdrSource, PassInputs, RunError,
    blocked, evaluate, obsolete_unjustified_decisions, personal, planning,
};
use crate::{plan::PlanPolicy, route::route_for_policy};
use agent_supervisor_collect::github::is_rate_limit_skipped;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AgentStatus, EventId, Forge, PartialError, Timestamp,
};
use agent_supervisor_process::{herdr::HerdrSnapshot, route::CodexbarRunner};
use agent_supervisor_store::store::{DecisionId, MachineState, RunMode, StatePaths};
use std::collections::{BTreeMap, BTreeSet};

#[expect(
    clippy::too_many_arguments,
    reason = "pass collection joins explicit read-only source boundaries"
)]
pub(super) fn collect_inputs(
    previous_state: Option<&MachineState>,
    mode: RunMode,
    now: Timestamp,
    state_path: String,
    herdr: &dyn HerdrSource,
    adapters: &[&dyn AdapterSource],
    codexbar: &dyn CodexbarRunner,
    blocked_config: BlockedConfig,
    blocked_scope: Option<&BlockedScope>,
    policy: &PlanPolicy,
) -> Result<PassInputs, RunError> {
    if let Some(prev) = &previous_state
        && now < *prev.updated_at()
    {
        return Err(RunError::ClockRegression {
            previous: prev.updated_at().clone(),
            current: now,
        });
    }

    let mut seen = BTreeSet::new();
    if adapters.is_empty()
        || adapters
            .iter()
            .any(|adapter| !seen.insert(adapter.adapter_id()))
    {
        return Err(RunError::InvalidConfig {
            reason: "sources must contain distinct adapters",
        });
    }
    let (herdr_snapshot, active_worktrees) = herdr
        .read_snapshot_with_worktrees()
        .map_err(RunError::Herdr)?;
    let mut adapter_results = Vec::new();
    let mut github_scope = None;
    let (linear, other): (Vec<_>, Vec<_>) = adapters
        .iter()
        .copied()
        .partition(|adapter| adapter.adapter_id() == AdapterId::Linear);
    for adapter in linear.into_iter().chain(other) {
        let expected = adapter.adapter_id();
        if expected == AdapterId::Github {
            github_scope = extract_github_scope(adapter).or(github_scope);
        }
        let memory = previous_state.and_then(|state| state.adapter_memory(expected));
        let merge_targets = match expected {
            AdapterId::Bitbucket => {
                let mut targets = super::pr_links::merge_targets(
                    &adapter_results,
                    previous_state,
                    policy,
                    Forge::Bitbucket,
                );
                if let Some(state) = previous_state.filter(|_| mode == RunMode::Live) {
                    add_workspace_merge_targets(&mut targets, state, &herdr_snapshot, policy);
                }
                targets
            }
            AdapterId::Github => {
                let mut targets = super::pr_links::merge_targets(
                    &adapter_results,
                    previous_state,
                    policy,
                    Forge::Github,
                );
                if let Some(state) = previous_state {
                    add_github_lifecycle_merge_targets(&mut targets, state);
                }
                targets
            }
            AdapterId::Linear | AdapterId::Gitlab => BTreeMap::new(),
        };
        let result = adapter.collect_for_pass(memory, now.clone(), &merge_targets)?;
        if result.adapter() != expected {
            return Err(RunError::AdapterMismatch {
                expected,
                found: result.adapter(),
            });
        }
        adapter_results.push(result);
    }
    super::pr_links::project(&mut adapter_results, previous_state, policy, adapters);
    let degraded = adapter_results
        .iter()
        .map(|result| {
            (
                result.adapter(),
                DegradedScopes::from_adapter_result(result),
            )
        })
        .collect();
    let route_decision = route_for_policy(codexbar, policy);
    let blocked_scope = BlockedScope::resolve(blocked_scope, adapters, &adapter_results, policy);

    Ok(PassInputs {
        mode,
        now,
        state_path,
        herdr_snapshot,
        active_worktrees,
        adapter_results,
        github_scope,
        degraded,
        route_decision,
        blocked_config,
        blocked_scope,
    })
}

pub(super) fn collect_for_dispatch(
    source: &dyn AdapterSource,
    state: &MachineState,
    herdr: &HerdrSnapshot,
    policy: &PlanPolicy,
    now: &Timestamp,
) -> Result<AdapterResult, RunError> {
    let adapter = source.adapter_id();
    let results: Vec<_> = state.adapters().values().cloned().collect();
    if adapter == AdapterId::Bitbucket {
        let mut targets =
            super::pr_links::merge_targets(&results, Some(state), policy, Forge::Bitbucket);
        if state.planning().session_cleanups.values().any(|record| {
            record.requires_publication_check()
                && record
                    .launch
                    .as_ref()
                    .is_some_and(|launch| launch.forge == Forge::Bitbucket)
        }) {
            add_workspace_merge_targets(&mut targets, state, herdr, policy);
        }
        if !targets.is_empty() {
            return source.collect_for_pass(state.adapter_memory(adapter), now.clone(), &targets);
        }
    } else if adapter == AdapterId::Github {
        let mut targets =
            super::pr_links::merge_targets(&results, Some(state), policy, Forge::Github);
        add_github_lifecycle_merge_targets(&mut targets, state);
        if !targets.is_empty() {
            return source.collect_for_pass(state.adapter_memory(adapter), now.clone(), &targets);
        }
    }
    source.collect_with_previous(state.adapter(adapter), now.clone())
}

fn extract_github_scope(
    adapter: &dyn AdapterSource,
) -> Option<crate::lifecycle::GithubAdapterScope> {
    let (repos, include_issues) = adapter.github_scope()?;
    Some(crate::lifecycle::GithubAdapterScope {
        repositories: repos
            .iter()
            .map(|repo| repo.repository_id().clone())
            .collect(),
        include_issues,
    })
}

fn add_github_lifecycle_merge_targets(
    targets: &mut BTreeMap<agent_supervisor_domain::RepositoryId, BTreeSet<String>>,
    state: &MachineState,
) {
    for entry in state.lifecycles().items().values() {
        if let agent_supervisor_domain::lifecycle::PullRequestLifecycle::Open { pr, .. } =
            entry.lifecycle.pull_request()
            && pr.key().forge() == Forge::Github
        {
            targets
                .entry(pr.key().repository().clone())
                .or_default()
                .insert(pr.key().to_string());
        }
    }
}

fn add_workspace_merge_targets(
    targets: &mut BTreeMap<agent_supervisor_domain::RepositoryId, BTreeSet<String>>,
    state: &MachineState,
    herdr_snapshot: &HerdrSnapshot,
    policy: &PlanPolicy,
) {
    for (terminal, record) in &state.planning().session_cleanups {
        let Some(launch) = record.launch.as_ref().filter(|launch| {
            launch.forge == Forge::Bitbucket
                && policy
                    .repositories
                    .get(&launch.repository)
                    .is_some_and(|rule| {
                        rule.policy != agent_supervisor_planning::RepositoryPolicy::Observe
                    })
        }) else {
            continue;
        };
        let agent = herdr_snapshot
            .agents()
            .iter()
            .find(|agent| agent.terminal_id().as_str() == terminal);
        if agent.is_some_and(|agent| agent.status() == AgentStatus::Working)
            || record.blocks_ticket_start() && !record.requires_publication_check()
        {
            continue;
        }
        let keys = targets.entry(launch.repository.clone()).or_default();
        keys.insert(format!("branch:{}", launch.branch));
        if policy.linear_target(&record.work_id) == Some(&launch.repository)
            && state
                .planning()
                .executions
                .get(&record.work_id)
                .is_some_and(|execution| {
                    execution.terminal_id == *terminal
                        && execution.submitted
                        && execution.verified
                        && execution.expects_pr
                        && agent.is_some_and(|agent| {
                            matches!(agent.status(), AgentStatus::Done | AgentStatus::Idle)
                                && agent.completion_seq() > execution.before_completion
                        })
                })
        {
            keys.insert(record.work_id.clone());
        }
    }
}

impl PassInputs {
    pub(super) fn enqueue(
        &self,
        state: &mut MachineState,
        paths: &StatePaths,
        policy: &PlanPolicy,
    ) -> Result<Vec<DecisionId>, RunError> {
        let mut ids = personal::enqueue_open_issues(
            state,
            paths,
            &self.degraded,
            &self.now,
            &self.herdr_snapshot,
            policy,
        )?;
        ids.extend(super::queue_new_decisions(
            state,
            super::human::requested_reviews(self, policy)?,
            paths,
            &mut BTreeMap::new(),
        )?);
        super::human::enrich_new_notifications(state, self)?;
        super::human::resume_parked_reviews(state, self, policy)?;
        Ok(ids)
    }

    pub(super) fn blocked_context(&self) -> blocked::BlockedPassContext<'_> {
        blocked::BlockedPassContext {
            herdr: &self.herdr_snapshot,
            worktrees: &self.active_worktrees,
            scope: &self.blocked_scope,
            refreshed: &self.degraded,
            now: &self.now,
            config: self.blocked_config,
        }
    }

    pub(super) fn derive_decisions(
        &self,
        state: &mut MachineState,
        new_events: &[EventId],
        obsoleted_decisions: &mut Vec<DecisionId>,
    ) -> Result<evaluate::DecisionDerivation, RunError> {
        let mut candidates = Vec::new();
        let mut reasons = BTreeMap::new();
        for (adapter, degraded) in &self.degraded {
            obsoleted_decisions.extend(obsolete_unjustified_decisions(
                state,
                *adapter,
                degraded,
                &self.herdr_snapshot,
                &self.now,
            )?);
            let derivation = evaluate::derive_new_decisions(
                new_events,
                state.adapters(),
                *adapter,
                degraded,
                &self.now,
            )
            .map_err(RunError::Store)?;
            candidates.extend(derivation.decisions);
            reasons.extend(derivation.reasons);
        }
        Ok(evaluate::DecisionDerivation {
            decisions: candidates,
            reasons,
        })
    }

    pub(super) fn plan(
        &self,
        state: &MachineState,
        policy: &PlanPolicy,
        paths: &StatePaths,
    ) -> Result<crate::plan::Plan, RunError> {
        planning::evaluate(
            state,
            &self.herdr_snapshot,
            &self.route_decision,
            &self.degraded,
            policy,
            &self.now,
            paths,
        )
    }

    pub(super) fn partial_errors(&self) -> Vec<PartialError> {
        self.herdr_snapshot
            .partial_errors()
            .iter()
            .cloned()
            .chain(
                self.adapter_results
                    .iter()
                    .flat_map(|result| result.partial_errors().iter().cloned()),
            )
            .collect()
    }

    pub(super) fn rate_limit_skipped(&self) -> bool {
        self.adapter_results.iter().any(is_rate_limit_skipped)
    }
}

pub(super) fn merge_herdr_partial_errors(
    partial_errors: &mut Vec<PartialError>,
    fresh: Option<&HerdrSnapshot>,
) {
    for err in fresh.into_iter().flat_map(HerdrSnapshot::partial_errors) {
        if !partial_errors.contains(err) {
            partial_errors.push(err.clone());
        }
    }
}
