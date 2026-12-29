use agent_supervisor_domain::{RepositoryId, Timestamp};
use agent_supervisor_planning::wakeup::WakeupPolicy;
use agent_supervisor_planning::{CapacityCaps, RepositoryPolicy, RepositoryRule};
use agent_supervisor_process::route::CodexbarRunner;
use agent_supervisor_runtime::plan::PlanPolicy;
use agent_supervisor_runtime::run::{
    AdapterSource, BlockedConfig, HerdrSource, RunError, RunPolicies, RunReport, WakeupDispatcher,
};
use agent_supervisor_store::store::StateStore;

pub(crate) fn policy() -> PlanPolicy {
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

pub(crate) fn run_pass(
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

pub(crate) fn run_pass_with_policy(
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

pub(crate) fn run_pass_with_blocked_config(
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

pub(crate) fn run_pass_with_budget(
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

pub(crate) struct PlannedDispatcher<D>(pub(crate) D);

impl<D: std::ops::Deref> std::ops::Deref for PlannedDispatcher<D> {
    type Target = D::Target;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<D: std::ops::Deref> agent_supervisor_runtime::run::WakeupDispatcher for PlannedDispatcher<D>
where
    D::Target: agent_supervisor_runtime::run::WakeupDispatcher,
{
    fn dispatch(
        &self,
        batch: &agent_supervisor_runtime::run::WakeupBatch,
    ) -> Result<agent_supervisor_runtime::run::WakeupOutcome, agent_supervisor_runtime::run::RunError>
    {
        self.0.dispatch(batch)
    }

    fn webhook_routing(&self) -> Option<&agent_supervisor_runtime::webhook::WebhookRoutingConfig> {
        self.0.webhook_routing()
    }

    fn resolve_webhook_target(
        &self,
        decision: &agent_supervisor_store::store::DecisionRecord,
        state: &agent_supervisor_store::store::MachineState,
        snapshot: &agent_supervisor_process::herdr::HerdrSnapshot,
    ) -> Result<
        agent_supervisor_runtime::webhook::WebhookRouteTarget,
        agent_supervisor_runtime::run::RunError,
    > {
        self.0.resolve_webhook_target(decision, state, snapshot)
    }

    fn dispatch_to_target(
        &self,
        target: &agent_supervisor_runtime::webhook::WebhookRouteTarget,
        batch: &agent_supervisor_runtime::run::WakeupBatch,
    ) -> Result<
        (
            agent_supervisor_runtime::run::WakeupOutcome,
            Option<agent_supervisor_webhook::WebhookDelivery>,
        ),
        agent_supervisor_runtime::run::RunError,
    > {
        self.0.dispatch_to_target(target, batch)
    }
}
