use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_planning::{CapacityCaps, RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    AdapterSource, BlockedConfig, HerdrSource, RunError, RunPolicies, RunReport, WakeupDispatcher,
};
use agent_supervisor_store::store::StateStore;

pub fn policy() -> PlanPolicy {
    PlanPolicy {
        repositories: [
            "acme/service",
            "acme-corp/service",
            "acme/docs",
            "acme-corp/web",
        ]
        .into_iter()
        .filter_map(|name| RepositoryId::parse(name).ok())
        .map(|repo| {
            (
                repo,
                RepositoryRule {
                    policy: RepositoryPolicy::Trusted,
                    user: Some("acme-user".into()),
                    active_cap: None,
                },
            )
        })
        .collect(),
        caps: CapacityCaps {
            active_agents: 128,
            open_tasks: 128,
            active_per_repo: 128,
            new_starts_per_pass: 1,
        },
        ..PlanPolicy::default()
    }
}

pub fn run_pass(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
) -> Result<RunReport, RunError> {
    agent_supervisor_runtime::run::run_pass_with_planning(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        &RunPolicies {
            planning: policy(),
            ..RunPolicies::default()
        },
    )
}

pub fn run_pass_with_policy(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    policy: &WakeupPolicy,
) -> Result<RunReport, RunError> {
    agent_supervisor_runtime::run::run_pass_with_planning(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        &RunPolicies {
            planning: self::policy(),
            wakeup: *policy,
            ..RunPolicies::default()
        },
    )
}

pub fn run_pass_with_blocked_config(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    config: BlockedConfig,
) -> Result<RunReport, RunError> {
    agent_supervisor_runtime::run::run_pass_with_planning(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        &RunPolicies {
            planning: policy(),
            blocked: config,
            ..RunPolicies::default()
        },
    )
}

pub fn run_pass_with_budget(
    store: &StateStore,
    now: Timestamp,
    herdr: &dyn HerdrSource,
    adapter: &dyn AdapterSource,
    codexbar: &dyn CodexbarRunner,
    dispatcher: &dyn WakeupDispatcher,
    policies: &RunPolicies,
) -> Result<RunReport, RunError> {
    agent_supervisor_runtime::run::run_pass_with_sources(
        store,
        now,
        herdr,
        &[adapter],
        codexbar,
        dispatcher,
        &RunPolicies {
            planning: policy(),
            ..policies.clone()
        },
    )
}
