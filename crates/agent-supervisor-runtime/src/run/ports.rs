use agent_supervisor_collect::{
    bitbucket::{
        BitbucketConfig, BitbucketPassHints, BktTransport, digest_bitbucket,
        digest_bitbucket_with_hints,
    },
    github::{DigestConfig, GithubRepo, GraphqlTransport, digest_github},
    linear::{LinearConfig, LinearTransport, collect_linear, collect_linear_with_previous},
};
use agent_supervisor_domain::{AdapterId, AdapterResult, ApiConsumption, RepositoryId, Timestamp};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    herdr::HerdrSnapshot,
    route::{Agent, RouteDecision},
};
use agent_supervisor_store::store::{AdapterMemory, DecisionRecord, MachineState, RunLock};
use agent_supervisor_webhook::{WebhookBatch, WebhookDecisionMeta, WebhookDelivery, WebhookError};
use serde::{Deserialize, Serialize};

pub use agent_supervisor_process::herdr::HerdrSource;

use super::RunError;
use crate::{
    plan::PlanPolicy,
    webhook::{WebhookRouteTarget, WebhookRoutingConfig},
};

pub trait AdapterSource {
    fn github_scope(&self) -> Option<(&[GithubRepo], bool)> {
        None
    }

    fn configured_repositories(&self) -> Vec<RepositoryId> {
        Vec::new()
    }

    /// Reads the actor for the forge credentials used by this source.
    ///
    /// # Errors
    /// Returns an error when the authenticated actor cannot be verified.
    fn cleanup_actor(&self) -> Result<Option<agent_supervisor_domain::ActorId>, RunError> {
        Ok(None)
    }

    /// Reads an individual ticket outside an active-only collection window.
    ///
    /// # Errors
    /// Returns an error if the source cannot verify the ticket.
    fn cleanup_ticket(
        &self,
        _work: &str,
    ) -> Result<Option<agent_supervisor_domain::Ticket>, RunError> {
        Ok(None)
    }

    fn adapter_id(&self) -> AdapterId;

    /// # Errors
    /// Returns an error when the adapter cannot collect its observations.
    fn collect_for_pass(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
        _merge_targets: &std::collections::BTreeMap<
            RepositoryId,
            std::collections::BTreeSet<String>,
        >,
    ) -> Result<AdapterResult, RunError> {
        self.collect_with_memory(memory, collected_at)
    }

    /// Collects a pass with persisted adapter memory available for polling guards and read hints.
    ///
    /// # Errors
    /// Returns [`RunError`] if memory conversion or collection fails.
    fn collect_with_memory(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        let previous = memory
            .map(|memory| memory.polling_result(self.adapter_id()))
            .transpose()
            .map_err(RunError::Validation)?;
        self.collect_with_previous(previous.as_ref(), collected_at)
    }

    /// Collects a pass with the previous observation available for adapter polling guards.
    ///
    /// # Errors
    /// Returns [`RunError`] if collection fails.
    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.collect(previous.map(AdapterResult::api_consumption), collected_at)
    }

    /// Collects a normalized [`AdapterResult`] for this pass.
    ///
    /// # Errors
    /// Returns [`RunError`] if adapter execution, transport, or validation fails.
    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError>;
}

#[derive(Debug, Clone)]
pub struct GithubAdapterSource<T: GraphqlTransport> {
    config: DigestConfig,
    transport: T,
}

impl<T: GraphqlTransport> GithubAdapterSource<T> {
    #[must_use]
    pub const fn new(config: DigestConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: GraphqlTransport> AdapterSource for GithubAdapterSource<T> {
    fn github_scope(&self) -> Option<(&[GithubRepo], bool)> {
        Some((&self.config.repositories, self.config.include_issues))
    }

    fn configured_repositories(&self) -> Vec<RepositoryId> {
        self.config
            .repositories
            .iter()
            .map(|repo| repo.repository_id().clone())
            .collect()
    }

    fn adapter_id(&self) -> AdapterId {
        AdapterId::Github
    }

    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        digest_github(
            &self.config,
            previous_consumption,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Digest)
    }
}

pub struct BitbucketAdapterSource<T> {
    config: BitbucketConfig,
    transport: T,
}

impl<T: BktTransport> BitbucketAdapterSource<T> {
    #[must_use]
    pub const fn new(config: BitbucketConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: BktTransport> AdapterSource for BitbucketAdapterSource<T> {
    fn cleanup_actor(&self) -> Result<Option<agent_supervisor_domain::ActorId>, RunError> {
        let invalid = || {
            agent_supervisor_collect::bitbucket::BitbucketError::InvalidResponse(
                "Bitbucket user response omitted the actor UUID".to_owned(),
            )
        };
        let response = self.transport.get("/user").map_err(RunError::Bitbucket)?;
        let user: serde_json::Value =
            serde_json::from_str(&response).map_err(|_| RunError::Bitbucket(invalid()))?;
        let uuid = user
            .get("uuid")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| RunError::Bitbucket(invalid()))?;
        agent_supervisor_domain::ActorId::parse(uuid)
            .map(Some)
            .map_err(RunError::Validation)
    }

    fn configured_repositories(&self) -> Vec<RepositoryId> {
        self.config.repositories().to_vec()
    }

    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn collect_with_memory(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.collect_for_pass(memory, collected_at, &std::collections::BTreeMap::new())
    }

    fn collect_for_pass(
        &self,
        memory: Option<&AdapterMemory>,
        collected_at: Timestamp,
        merge_targets: &std::collections::BTreeMap<
            RepositoryId,
            std::collections::BTreeSet<String>,
        >,
    ) -> Result<AdapterResult, RunError> {
        let previous = memory
            .map(|memory| memory.polling_result(AdapterId::Bitbucket))
            .transpose()
            .map_err(RunError::Validation)?;
        let mut hints =
            memory.map_or_else(BitbucketPassHints::default, |memory| BitbucketPassHints {
                known_heads: memory.pull_request_heads(),
                open_task_prs: memory.open_task_pull_requests(),
                merge_targets: std::collections::BTreeMap::new(),
            });
        hints.merge_targets.clone_from(merge_targets);
        digest_bitbucket_with_hints(
            &self.config,
            previous.as_ref(),
            &hints,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Bitbucket)
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        digest_bitbucket(&self.config, previous, collected_at, &self.transport)
            .map_err(RunError::Bitbucket)
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        self.collect_with_previous(None, collected_at)
    }
}

#[derive(Debug, Clone)]
pub struct LinearAdapterSource<T: LinearTransport> {
    config: LinearConfig,
    transport: T,
}

impl<T: LinearTransport> LinearAdapterSource<T> {
    #[must_use]
    pub const fn new(config: LinearConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: LinearTransport> AdapterSource for LinearAdapterSource<T> {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Linear
    }

    fn cleanup_ticket(
        &self,
        work: &str,
    ) -> Result<Option<agent_supervisor_domain::Ticket>, RunError> {
        agent_supervisor_collect::linear::read_cleanup_issue(&self.config, work, &self.transport)
            .map_err(RunError::Linear)
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        now: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        collect_linear_with_previous(&self.config, previous, now, &self.transport)
            .map_err(RunError::Linear)
    }

    fn collect(
        &self,
        previous_consumption: Option<&ApiConsumption>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        collect_linear(
            &self.config,
            previous_consumption,
            collected_at,
            &self.transport,
        )
        .map_err(RunError::Linear)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeupBatch {
    pub evaluated_at: Timestamp,
    pub route: RouteDecision,
    pub decisions: Vec<DecisionRecord>,
}

impl WebhookBatch for WakeupBatch {
    fn evaluated_at(&self) -> &Timestamp {
        &self.evaluated_at
    }

    fn recommended_agent(&self) -> Agent {
        self.route.agent
    }

    fn decision_metadata(&self) -> Result<Vec<WebhookDecisionMeta>, WebhookError> {
        self.decisions
            .iter()
            .map(crate::webhook::decision_metadata)
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeupOutcome {
    Sent,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CiInterventionAction {
    Deliver,
    SuppressLocallyHandled,
    Obsolete { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinishedWithoutPrAction {
    Deliver,
    Suppress {
        work_id: Option<String>,
        reset_confirmation: bool,
    },
    Obsolete {
        reason: String,
        work_id: Option<String>,
    },
}

pub trait WakeupDispatcher {
    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        true
    }

    fn batch_limit(&self) -> usize {
        usize::MAX
    }

    /// Recovers durable launch intents without resubmitting uncertain prompts.
    ///
    /// # Errors
    /// Returns observation or persistence failures.
    fn recover(
        &self,
        _lock: &RunLock,
        _state: &mut MachineState,
        _now: &Timestamp,
    ) -> Result<(), RunError> {
        Ok(())
    }

    /// Records non-launching human workflow steps observed in the current plan without consuming
    /// a launch slot or sending an agent prompt.
    ///
    /// # Errors
    /// Returns workflow resolution or state persistence failures.
    fn record_human_steps(
        &self,
        _lock: &RunLock,
        _state: &mut MachineState,
        _planned: &crate::plan::Plan,
        _justified_pending: &[DecisionRecord],
        _policy: &PlanPolicy,
        _now: &Timestamp,
    ) -> Result<(), RunError> {
        Ok(())
    }

    /// Dispatches a reserved step through the selected delivery boundary.
    ///
    /// # Errors
    /// Returns delivery, start verification or persistence failures.
    fn dispatch_planned(
        &self,
        _lock: &RunLock,
        _state: &mut MachineState,
        batch: &WakeupBatch,
        _selected: &[Candidate],
        _policy: &PlanPolicy,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.dispatch_with_receipt(batch)
    }

    /// Dispatches a grouped wake-up carrying all justified `pending` decisions.
    ///
    /// # Errors
    /// Returns [`RunError`] if delivery fails.
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError>;

    /// # Errors
    /// Returns the dispatch error if delivery fails.
    fn dispatch_with_receipt(
        &self,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.dispatch(batch).map(|outcome| (outcome, None))
    }

    fn webhook_routing(&self) -> Option<&WebhookRoutingConfig> {
        None
    }

    /// Resolves which webhook destination should receive `decision`.
    ///
    /// # Errors
    /// Returns [`RunError`] if routing is ambiguous or invalid.
    fn resolve_webhook_target(
        &self,
        _decision: &DecisionRecord,
        _state: &MachineState,
        _herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        Ok(WebhookRouteTarget::Legacy)
    }

    /// Dispatches a grouped wake-up to the resolved webhook destination.
    ///
    /// # Errors
    /// Returns [`RunError`] if delivery fails or the target destination is unavailable.
    fn dispatch_to_target(
        &self,
        target: &WebhookRouteTarget,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        match target {
            WebhookRouteTarget::Legacy => self.dispatch_with_receipt(batch),
            WebhookRouteTarget::Named { destination, .. } => Err(RunError::WakeupDispatch {
                message: format!("unknown webhook destination `{destination}`"),
            }),
        }
    }

    /// Evaluates whether a pending `ci_intervention` decision should be delivered via webhook,
    /// suppressed because local CI repair can handle it, or marked obsolete.
    ///
    /// # Errors
    /// Returns [`RunError`] if live forge or workflow verification fails.
    fn evaluate_ci_intervention(
        &self,
        _decision: &DecisionRecord,
        _state: &MachineState,
        _herdr: &HerdrSnapshot,
        _policy: &PlanPolicy,
        _eligible: &[DecisionRecord],
    ) -> Result<CiInterventionAction, RunError> {
        Ok(CiInterventionAction::Deliver)
    }

    /// Rechecks the bound Herdr session immediately before delivering a `finished_without_pr`
    /// webhook so resumed or blocked sessions are never notified.
    ///
    /// # Errors
    /// Returns [`RunError`] if live Herdr observation fails.
    fn recheck_finished_without_pr(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &dyn HerdrSource,
    ) -> Result<FinishedWithoutPrAction, RunError> {
        let snapshot = herdr.read_snapshot().map_err(RunError::Herdr)?;
        Ok(super::dispatch::recheck_finished_without_pr_snapshot(
            decision, state, &snapshot,
        ))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledWakeupDispatcher;

impl WakeupDispatcher for DisabledWakeupDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        Ok(WakeupOutcome::Skipped)
    }
}
