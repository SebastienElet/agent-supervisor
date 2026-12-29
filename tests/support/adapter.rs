use std::{error::Error, sync::Mutex};

use agent_supervisor_collect::github::DigestError;
use agent_supervisor_domain::{
    AdapterId, AdapterResult, AdapterResultInput, ApiConsumption, ConsumptionUnit, PartialError,
    PullRequest, RepositoryId, SCHEMA_VERSION, Ticket, Timestamp,
};
use agent_supervisor_runtime::run::{
    AdapterSource, RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome,
};
use agent_supervisor_store::store::{DecisionId, RunLockAcquisition, StateStore};

pub(crate) struct StaticAdapter {
    adapter: AdapterId,
    result: Result<AdapterResult, String>,
    repositories: Vec<RepositoryId>,
}

impl StaticAdapter {
    pub(crate) const fn ok(result: AdapterResult) -> Self {
        Self {
            adapter: result.adapter(),
            result: Ok(result),
            repositories: Vec::new(),
        }
    }

    pub(crate) fn failing(adapter: AdapterId, message: &str) -> Self {
        Self {
            adapter,
            result: Err(message.to_owned()),
            repositories: Vec::new(),
        }
    }

    pub(crate) fn with_repositories(mut self, repositories: Vec<RepositoryId>) -> Self {
        self.repositories = repositories;
        self
    }
}

impl AdapterSource for StaticAdapter {
    fn configured_repositories(&self) -> Vec<RepositoryId> {
        self.repositories.clone()
    }

    fn adapter_id(&self) -> AdapterId {
        self.adapter
    }

    fn collect(
        &self,
        _previous_consumption: Option<&ApiConsumption>,
        _collected_at: Timestamp,
    ) -> Result<AdapterResult, RunError> {
        match &self.result {
            Ok(result) => Ok(result.clone()),
            Err(message) => Err(RunError::Digest(DigestError::CommandFailed {
                exit_code: Some(1),
                stderr: message.clone(),
            })),
        }
    }
}

enum DispatchBehavior {
    Outcome(WakeupOutcome),
    WebhookRejected(u16),
    DispatchError(String),
}

pub(crate) struct RecordingDispatcher {
    behavior: DispatchBehavior,
    uses_webhook_for_planned: bool,
    batches: Mutex<Vec<WakeupBatch>>,
}

impl RecordingDispatcher {
    pub(crate) const fn accepting() -> Self {
        Self {
            behavior: DispatchBehavior::Outcome(WakeupOutcome::Sent),
            uses_webhook_for_planned: true,
            batches: Mutex::new(Vec::new()),
        }
    }

    pub(crate) const fn skipping() -> Self {
        Self {
            behavior: DispatchBehavior::Outcome(WakeupOutcome::Skipped),
            uses_webhook_for_planned: true,
            batches: Mutex::new(Vec::new()),
        }
    }

    pub(crate) const fn failing_webhook(status_code: u16) -> Self {
        Self {
            behavior: DispatchBehavior::WebhookRejected(status_code),
            uses_webhook_for_planned: true,
            batches: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing_dispatch(message: &str) -> Self {
        Self {
            behavior: DispatchBehavior::DispatchError(message.to_owned()),
            uses_webhook_for_planned: true,
            batches: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing(message: &str) -> Self {
        Self::failing_dispatch(message)
    }

    pub(crate) const fn without_planned_webhook(mut self) -> Self {
        self.uses_webhook_for_planned = false;
        self
    }

    pub(crate) fn batches(&self) -> Vec<WakeupBatch> {
        self.batches
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub(crate) fn sent_ids(&self) -> Vec<String> {
        self.batches()
            .into_iter()
            .flat_map(|batch| batch.decisions)
            .map(|decision| decision.id().to_string())
            .collect()
    }
}

impl WakeupDispatcher for RecordingDispatcher {
    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        self.uses_webhook_for_planned
    }

    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        if let Ok(mut guard) = self.batches.lock() {
            guard.push(batch.clone());
        }
        match &self.behavior {
            DispatchBehavior::Outcome(outcome) => Ok(*outcome),
            DispatchBehavior::WebhookRejected(status_code) => Err(RunError::WebhookRejected {
                status_code: *status_code,
            }),
            DispatchBehavior::DispatchError(message) => Err(RunError::WakeupDispatch {
                message: message.clone(),
            }),
        }
    }
}

pub(crate) fn github_adapter(
    at: &Timestamp,
    pull_requests: Vec<PullRequest>,
    tickets: Vec<Ticket>,
    partial_errors: Vec<PartialError>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            25,
            Some(4800),
            Some(5000),
            Some(Timestamp::parse("2026-12-31T23:59:59Z")?),
        )?,
        pull_requests,
        tickets,
        partial_errors,
    })?)
}

pub(crate) fn empty_github_adapter(
    collected_at: Timestamp,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Github,
        collected_at,
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Points,
            0,
            Some(5000),
            Some(5000),
            None,
        )?,
        pull_requests: Vec::new(),
        tickets: Vec::new(),
        partial_errors: Vec::new(),
    })?)
}

pub(crate) fn linear_adapter(
    at: &Timestamp,
    tickets: Vec<Ticket>,
) -> Result<AdapterResult, Box<dyn Error>> {
    Ok(AdapterResult::new(AdapterResultInput {
        schema_version: SCHEMA_VERSION,
        adapter: AdapterId::Linear,
        collected_at: at.clone(),
        api_consumption: ApiConsumption::new(
            ConsumptionUnit::Requests,
            1,
            Some(999),
            Some(1000),
            None,
        )?,
        pull_requests: Vec::new(),
        tickets,
        partial_errors: Vec::new(),
    })?)
}

pub(crate) fn record_handled_decisions(
    store: &StateStore,
    ids: &[DecisionId],
    at: &Timestamp,
) -> Result<(), Box<dyn Error>> {
    let RunLockAcquisition::Acquired(lock) = store.try_acquire_run_lock()? else {
        return Err("expected run lock to record handled decision".into());
    };
    if let Some(mut state) = lock.load_state()? {
        for id in ids {
            state.mark_decision_handled(id, at.clone(), None, None)?;
        }
        lock.save_state(&state)?;
    }
    lock.release()?;
    Ok(())
}
