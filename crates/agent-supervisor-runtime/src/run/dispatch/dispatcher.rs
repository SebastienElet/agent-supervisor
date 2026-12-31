use super::{
    CommandRunnerBridge, DispatchCommand, WorkflowDispatcher, ci, error, finish_alerts, recovery,
    resolved_step_for_candidate,
};
use crate::{
    plan::PlanPolicy,
    run::{
        CiInterventionAction, FinishedWithoutPrAction, HerdrSource, RunError, WakeupBatch,
        WakeupDispatcher, WakeupOutcome, planning,
    },
    webhook::{WebhookRouteTarget, WebhookRoutingConfig},
};
use agent_supervisor_domain::{Forge, HerdrId, HerdrRuntime, PartialError, PullRequest, Timestamp};
use agent_supervisor_forge::dispatch::{
    BitbucketDispatchAdapter, DispatchForgePort, GithubDispatchAdapter,
};
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_process::{
    git::JsonGitAdapter,
    herdr::{HerdrCliAdapter, HerdrControlPort, HerdrCoreControlAdapter, HerdrSnapshot},
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunLock};
use agent_supervisor_webhook::WebhookDelivery;

impl<C: DispatchCommand> WakeupDispatcher for WorkflowDispatcher<C> {
    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        false
    }

    fn completion_confirm_secs(&self) -> u64 {
        u64::from(self.config.completion_confirm_secs.get())
    }

    fn dispatch_supervisor_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        self.notifications.dispatch_supervisor_failure(now)
    }

    fn dispatch_self_update_failure(
        &self,
        now: &agent_supervisor_domain::Timestamp,
        report: &crate::self_update::SelfUpdateReport,
    ) -> Result<Option<WebhookDelivery>, RunError> {
        self.notifications.dispatch_self_update_failure(now, report)
    }

    fn dispatch(&self, batch: &WakeupBatch) -> Result<WakeupOutcome, RunError> {
        self.notifications.dispatch(batch)
    }
    fn dispatch_with_receipt(
        &self,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.notifications.dispatch_with_receipt(batch)
    }
    fn webhook_routing(&self) -> Option<&WebhookRoutingConfig> {
        self.notifications.webhook_routing()
    }

    fn resolve_webhook_target(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
    ) -> Result<WebhookRouteTarget, RunError> {
        self.notifications
            .resolve_webhook_target(decision, state, herdr)
    }
    fn dispatch_to_target(
        &self,
        target: &WebhookRouteTarget,
        batch: &WakeupBatch,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        self.notifications.dispatch_to_target(target, batch)
    }

    fn evaluate_ci_intervention(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        herdr: &HerdrSnapshot,
        policy: &PlanPolicy,
        eligible: &[DecisionRecord],
    ) -> Result<CiInterventionAction, RunError> {
        let bridge = CommandRunnerBridge(&self.commands);
        let github_port = GithubDispatchAdapter { commands: &bridge };
        let bitbucket_port = BitbucketDispatchAdapter {
            commands: &bridge,
            context: self.config.bkt_context.as_deref(),
        };
        let forge_port: &dyn DispatchForgePort = if ci::decision_pull_request(decision, state)
            .is_some_and(|pr| pr.forge() == Forge::Bitbucket)
        {
            &bitbucket_port
        } else {
            &github_port
        };
        ci::evaluate_intervention(
            &self.config,
            forge_port,
            decision,
            state,
            herdr,
            policy,
            eligible,
        )
    }

    fn recheck_finished_without_pr(
        &self,
        decision: &DecisionRecord,
        state: &MachineState,
        _herdr: &dyn HerdrSource,
    ) -> Result<FinishedWithoutPrAction, RunError> {
        let runtime = state
            .planning()
            .executions
            .iter()
            .find(|(work, execution)| {
                finish_alerts::matches_finished_without_pr_alert(state, work, execution, decision)
            })
            .map_or(HerdrRuntime::Tui, |(_, execution)| execution.runtime);
        let bridge = CommandRunnerBridge(&self.commands);
        let tui_herdr = HerdrCliAdapter { commands: &bridge };
        let core_herdr = HerdrCoreControlAdapter::new(&bridge);
        let herdr_port: &dyn HerdrControlPort = match runtime {
            HerdrRuntime::Tui => &tui_herdr,
            HerdrRuntime::Core => &core_herdr,
        };
        let snapshot = herdr_port.snapshot().map_err(error)?;
        Ok(finish_alerts::recheck_from_dispatch_snapshot(
            decision, state, &snapshot,
        ))
    }

    fn reconcile_worktree_collisions(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        policy: &PlanPolicy,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let bridge = CommandRunnerBridge(&self.commands);
        let git_port = JsonGitAdapter { commands: &bridge };
        recovery::reconcile_worktree_collisions(&self.config, &git_port, lock, state, policy, now)
    }

    fn recover(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let (has_tui, has_core) = active_recovery_runtimes(state);
        let bridge = CommandRunnerBridge(&self.commands);
        let tui_result = if has_tui {
            let herdr_port = HerdrCliAdapter { commands: &bridge };
            Some(recovery::recover_for_runtime(
                &herdr_port,
                HerdrRuntime::Tui,
                lock,
                state,
                now,
                self.config.completion_confirm_secs,
            ))
        } else {
            None
        };
        let core_result = if has_core {
            let herdr_port = HerdrCoreControlAdapter::new(&bridge);
            Some(recovery::recover_for_runtime(
                &herdr_port,
                HerdrRuntime::Core,
                lock,
                state,
                now,
                self.config.completion_confirm_secs,
            ))
        } else {
            None
        };
        match (tui_result, core_result) {
            (Some(Err(err)), None) | (None | Some(Err(_)), Some(Err(err))) => {
                return Err(err);
            }
            _ => {}
        }
        recovery::silence_waits(&self.config, state, now)
    }

    fn reconcile_direct_reviews(
        &self,
        state: &mut MachineState,
        pull_requests: &[&PullRequest],
        policy: &PlanPolicy,
        herdr: &HerdrSnapshot,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        Self::reconcile_direct_reviews(self, state, pull_requests, policy, herdr, now)
    }

    fn record_human_steps(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        planned: &crate::plan::Plan,
        justified_pending: &[DecisionRecord],
        policy: &PlanPolicy,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        recovery::record_human_steps(
            &self.config,
            lock,
            state,
            planned,
            justified_pending,
            policy,
            now,
        )
    }

    fn dispatch_planned(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        selected: &[Candidate],
        policy: &PlanPolicy,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        let mut diagnostics = Vec::new();
        self.dispatch_planned_with_diagnostics(
            lock,
            state,
            batch,
            selected,
            policy,
            &mut diagnostics,
        )
    }

    fn dispatch_planned_with_diagnostics(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        selected: &[Candidate],
        policy: &PlanPolicy,
        diagnostics: &mut Vec<PartialError>,
    ) -> Result<(WakeupOutcome, Option<WebhookDelivery>), RunError> {
        let [candidate] = selected else {
            return Err(error("direct dispatch requires one selected step"));
        };
        let mut candidate = candidate.clone();
        if candidate.repository.is_none() {
            candidate.repository = policy.candidate_repository(&candidate).cloned();
        }
        if candidate
            .repository
            .as_ref()
            .and_then(|repo| policy.repositories.get(repo))
            .is_none_or(|rule| rule.policy == RepositoryPolicy::Observe)
        {
            return Ok((WakeupOutcome::Skipped, None));
        }
        if candidate.kind == agent_supervisor_planning::CandidateKind::Review
            && candidate
                .repository
                .as_ref()
                .and_then(|repo| policy.workflow_resolutions.get(repo))
                .is_some_and(|resolution| resolution.resolved.review.is_some())
        {
            return self
                .dispatch_review(lock, state, batch)
                .map(|outcome| (outcome, None));
        }
        let selection = candidate
            .repository
            .as_ref()
            .and_then(|repo| policy.workflow_resolutions.get(repo))
            .map(|resolution| {
                resolved_step_for_candidate(resolution, &candidate, batch.decisions.first(), state)
                    .map(|resolved| resolved.profile_selection)
            })
            .transpose()
            .map_err(|event| error(format!("no resolved workflow step for {event}")))?
            .flatten();
        let planning::DispatchTarget::Launch(planned) = planning::select_dispatch_target(
            &batch.route,
            selection,
            policy,
            state,
            &candidate,
            &batch.evaluated_at,
        ) else {
            return Ok((WakeupOutcome::Skipped, None));
        };
        if let Some(execution) = state
            .planning()
            .executions
            .get(&candidate.work_id)
            .filter(|execution| execution.decision_id == candidate.id)
            && execution.profile.as_ref() != planned.as_ref()
        {
            return Err(error("reserved profile changed; human review required"));
        }
        if candidate.kind == agent_supervisor_planning::CandidateKind::Review
            && !self.may_launch_direct_review(state, batch, &candidate, policy)?
        {
            lock.save_state(state).map_err(RunError::Store)?;
            return Ok((WakeupOutcome::Skipped, None));
        }
        self.launch(
            lock,
            state,
            batch,
            &candidate,
            planned.as_ref(),
            diagnostics,
        )
        .map(|outcome| (outcome, None))
    }
}

fn active_recovery_runtimes(state: &MachineState) -> (bool, bool) {
    let mut has_tui = false;
    let mut has_core = false;
    for execution in state.planning().executions.values() {
        match execution.runtime {
            HerdrRuntime::Tui => has_tui = true,
            HerdrRuntime::Core => has_core = true,
        }
    }
    for (terminal, record) in &state.planning().session_cleanups {
        if record.closed || record.request.is_some() || record.retained.is_none() {
            continue;
        }
        let runtime = record.launch.as_ref().map_or_else(
            || HerdrId::parse(terminal).map_or(HerdrRuntime::Tui, |id| id.runtime()),
            |launch| launch.runtime,
        );
        match runtime {
            HerdrRuntime::Tui => has_tui = true,
            HerdrRuntime::Core => has_core = true,
        }
    }
    (has_tui, has_core)
}
