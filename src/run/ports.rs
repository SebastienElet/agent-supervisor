use serde::{Deserialize, Serialize};

use crate::{
    digest::{DigestConfig, GraphqlTransport, digest_github},
    herdr::{HerdrError, HerdrSnapshot, HerdrSnapshotReader},
    route::RouteDecision,
    state::{AdapterId, AdapterResult, ApiConsumption, Timestamp},
    store::DecisionRecord,
};

use super::RunError;

pub trait HerdrSource {
    /// Reads a validated read-only Herdr snapshot.
    ///
    /// # Errors
    /// Returns [`HerdrError`] if execution or snapshot validation fails.
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError>;
}

impl HerdrSource for HerdrSnapshotReader {
    fn read_snapshot(&self) -> Result<HerdrSnapshot, HerdrError> {
        Self::read_snapshot(self)
    }
}

pub trait AdapterSource {
    fn github_scope(&self) -> Option<(&[crate::digest::GithubRepo], bool)> {
        None
    }

    fn adapter_id(&self) -> AdapterId;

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
    fn github_scope(&self) -> Option<(&[crate::digest::GithubRepo], bool)> {
        Some((&self.config.repositories, self.config.include_issues))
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
    config: crate::bitbucket::BitbucketConfig,
    transport: T,
}

impl<T: crate::bitbucket::BktTransport> BitbucketAdapterSource<T> {
    #[must_use]
    pub const fn new(config: crate::bitbucket::BitbucketConfig, transport: T) -> Self {
        Self { config, transport }
    }
}

impl<T: crate::bitbucket::BktTransport> AdapterSource for BitbucketAdapterSource<T> {
    fn adapter_id(&self) -> AdapterId {
        AdapterId::Bitbucket
    }

    fn collect_with_previous(
        &self,
        previous: Option<&AdapterResult>,
        collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        crate::bitbucket::digest_bitbucket(&self.config, previous, collected_at, &self.transport)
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeupBatch {
    pub evaluated_at: Timestamp,
    pub route: RouteDecision,
    pub decisions: Vec<DecisionRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeupOutcome {
    Sent,
    Skipped,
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
        _lock: &crate::store::RunLock,
        _state: &mut crate::store::MachineState,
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
        lock: &crate::store::RunLock,
        state: &mut crate::store::MachineState,
        batch: &WakeupBatch,
        selected: &[crate::plan::Candidate],
        _policy: &crate::plan::PlanPolicy,
    ) -> Result<(WakeupOutcome, Option<crate::webhook::WebhookDelivery>), RunError> {
        super::planning::reserve(state, selected, &batch.evaluated_at, false);
        lock.save_state(state).map_err(RunError::Store)?;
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
    ) -> Result<(WakeupOutcome, Option<crate::webhook::WebhookDelivery>), RunError> {
        self.dispatch(batch).map(|outcome| (outcome, None))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledWakeupDispatcher;

impl WakeupDispatcher for DisabledWakeupDispatcher {
    fn dispatch(&self, _batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        Ok(WakeupOutcome::Skipped)
    }
}
