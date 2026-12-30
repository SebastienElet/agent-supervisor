use agent_supervisor_domain::{PullRequest, Timestamp};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    herdr::{HerdrSnapshot, HerdrSource},
    route::{Agent, RouteDecision},
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunLock};
use agent_supervisor_webhook::{WebhookBatch, WebhookDecisionMeta, WebhookDelivery, WebhookError};
use serde::{Deserialize, Serialize};

use crate::{
    plan::PlanPolicy,
    run::RunError,
    webhook::{WebhookRouteTarget, WebhookRoutingConfig},
};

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
    DeliverLogUnavailable {
        fingerprint: String,
        diagnostic: String,
    },
    SuppressLocallyHandled,
    Obsolete {
        reason: String,
    },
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
    fn accepts_planned_dispatch(&self) -> bool {
        true
    }

    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        true
    }

    /// # Errors
    /// Returns an error when the supervisor failure alert could not be delivered.
    fn dispatch_supervisor_failure(
        &self,
        _now: &Timestamp,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        Ok(None)
    }

    /// # Errors
    /// Returns an error when the self-update failure alert could not be delivered.
    fn dispatch_self_update_failure(
        &self,
        _now: &Timestamp,
        _report: &crate::self_update::SelfUpdateReport,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        Ok(None)
    }

    fn batch_limit(&self) -> usize {
        usize::MAX
    }

    fn completion_confirm_secs(&self) -> u64 {
        u64::from(crate::run::dispatch::DEFAULT_COMPLETION_CONFIRM_SECS)
    }

    /// Re-evaluates active worktree-collision human waits and reopens decisions whose colliding
    /// checkout no longer exists or now matches the expected repository and branch.
    ///
    /// # Errors
    /// Returns observation or persistence failures.
    fn reconcile_worktree_collisions(
        &self,
        _lock: &RunLock,
        _state: &mut MachineState,
        _policy: &PlanPolicy,
        _now: &Timestamp,
    ) -> Result<(), RunError> {
        Ok(())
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

    /// # Errors
    /// Returns an error if review reconciliation cannot update machine state.
    fn reconcile_direct_reviews(
        &self,
        _state: &mut MachineState,
        _pull_requests: &[&PullRequest],
        _policy: &PlanPolicy,
        _herdr: &HerdrSnapshot,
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

    /// Dispatches a reserved step and appends non-fatal diagnostics to `diagnostics`.
    ///
    /// # Errors
    /// Returns delivery, start verification or persistence failures.
    fn dispatch_planned_with_diagnostics(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        selected: &[Candidate],
        policy: &PlanPolicy,
        _diagnostics: &mut Vec<agent_supervisor_domain::PartialError>,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.dispatch_planned(lock, state, batch, selected, policy)
    }

    /// Dispatches a grouped wake-up carrying all justified `pending` decisions.
    ///
    /// Implementors must override at least one of [`Self::dispatch`] or
    /// [`Self::dispatch_with_receipt`].
    ///
    /// # Errors
    /// Returns [`RunError`] if delivery fails.
    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.dispatch_with_receipt(batch)
            .map(|(outcome, _)| outcome)
    }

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
        Ok(crate::run::dispatch::recheck_finished_without_pr_snapshot(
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
