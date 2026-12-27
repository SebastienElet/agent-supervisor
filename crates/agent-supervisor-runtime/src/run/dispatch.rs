mod ci;
mod command;
mod finish_alerts;
mod herdr;
pub(crate) use herdr::{agent_name, workspace_label};
mod model;
mod notifications;
mod policy;
pub(crate) use finish_alerts::matches_finished_without_pr_alert;
pub(in crate::run) use finish_alerts::{
    bound_session_status as bound_finished_without_pr_status,
    recheck_from_herdr_snapshot as recheck_finished_without_pr_snapshot,
};
pub(super) use notifications::{NotificationDispatch, is_notification, notify};
mod recovery;
pub(crate) use recovery::has_confirmed_missing_pr;
pub(in crate::run) use recovery::prune_bindings;
use recovery::verify_session_profile;
mod start_alerts;
pub(crate) use start_alerts::matches_start_unverified_alert;
mod workflow;
pub(super) use workflow::resolved_step_for_candidate;

pub use ci::{FailureClass, classify_failure};
pub use command::{CommandRunnerBridge, DispatchCommand, SystemDispatchCommand};
pub use model::{
    DEFAULT_COMPLETION_CONFIRM_SECS, DispatchConfig, DispatchRepository, Execution, Session,
};

use agent_supervisor_config::{Action, ResolvedProfile, WorkflowForge};
use agent_supervisor_domain::{Forge, Timestamp};
use agent_supervisor_forge::dispatch::{
    BitbucketDispatchAdapter, DispatchForgePort, DispatchLinearPort, GithubDispatchAdapter,
    LinearDispatchAdapter,
};
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_process::{
    git::{GitDispatchPort, JsonGitAdapter},
    herdr::{HerdrCliAdapter, HerdrControlPort, HerdrSnapshot},
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunLock};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{
        CiInterventionAction, FinishedWithoutPrAction, HerdrSource, RunError, WakeupBatch,
        WakeupDispatcher, WakeupOutcome,
    },
    webhook::{WebhookRouteTarget, WebhookRoutingConfig},
};

pub struct WorkflowDispatcher<C> {
    pub config: DispatchConfig,
    pub commands: C,
    pub notifications: Box<dyn WakeupDispatcher>,
}

fn error(message: impl Into<String>) -> RunError {
    RunError::WakeupDispatch {
        message: message.into(),
    }
}

#[derive(Clone, Copy)]
struct DispatchPorts<'a> {
    herdr: &'a dyn HerdrControlPort,
    git: &'a dyn GitDispatchPort,
    forge: &'a dyn DispatchForgePort,
    linear: &'a dyn DispatchLinearPort,
}

impl<C: DispatchCommand> WorkflowDispatcher<C> {
    fn launch(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        planned: Option<&ResolvedProfile>,
    ) -> Result<WakeupOutcome, RunError> {
        let (repo, entry) = workflow::resolve_checkout(&self.config, candidate)?;
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr_port = HerdrCliAdapter { commands: &bridge };
        let git_port = JsonGitAdapter { commands: &bridge };
        let github_port = GithubDispatchAdapter { commands: &bridge };
        let bitbucket_port = BitbucketDispatchAdapter {
            commands: &bridge,
            context: self.config.bkt_context.as_deref(),
        };
        let linear_port = LinearDispatchAdapter {
            commands: &bridge,
            workspace: self.config.linear_workspace.as_deref(),
        };
        let forge_port: &dyn DispatchForgePort = match entry.forge {
            WorkflowForge::Github => &github_port,
            WorkflowForge::Bitbucket => &bitbucket_port,
        };
        let ports = DispatchPorts {
            herdr: &herdr_port,
            git: &git_port,
            forge: forge_port,
            linear: &linear_port,
        };
        if batch
            .decisions
            .iter()
            .any(crate::run::human::is_inactive_pr_decision)
        {
            return Ok(WakeupOutcome::Skipped);
        }
        self.launch_with_ports(ports, repo, entry, lock, state, batch, candidate, planned)
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "launch validates checkout, workflow, provider and session before direct submission"
    )]
    fn launch_with_ports(
        &self,
        ports: DispatchPorts<'_>,
        repo: &agent_supervisor_domain::RepositoryId,
        entry: &DispatchRepository,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        planned: Option<&ResolvedProfile>,
    ) -> Result<WakeupOutcome, RunError> {
        let cwd = entry.checkout.as_path();
        let forge_kind = Forge::from(entry.forge);
        let prior_snapshot = if state.planning().executions.contains_key(&candidate.work_id) {
            let snapshot = ports.herdr.snapshot().map_err(error)?;
            recovery::prune_dispatch_snapshot(state, &snapshot, &batch.evaluated_at)?;
            Some(snapshot)
        } else {
            None
        };
        let launch = workflow::resolve(
            &self.config,
            ports.forge,
            ports.linear,
            batch,
            candidate,
            state,
            planned,
        )?;
        if launch.definition.action != Some(Action::Agent) {
            if launch.definition.action == Some(Action::Human) {
                recovery::alert(
                    state,
                    &batch.decisions,
                    "workflow_human",
                    "Workflow requires human intervention",
                    &batch.evaluated_at,
                )?;
            }
            return Ok(WakeupOutcome::Skipped);
        }
        let ci = match ci::gate(ports.forge, batch, candidate, state)? {
            ci::CiGate::Skip => return Ok(WakeupOutcome::Skipped),
            ci::CiGate::Launch(ci) => ci,
        };
        if !ports
            .git
            .repository_matches(&cwd.to_string_lossy(), forge_kind, repo.as_str())
            .map_err(error)?
        {
            return Err(error(
                "trusted checkout origin does not match the candidate repository",
            ));
        }
        let snapshot = prior_snapshot.map_or_else(|| ports.herdr.snapshot().map_err(error), Ok)?;
        let existing = herdr::find(ports.git, &snapshot, candidate, forge_kind, &launch.branch)?;
        if existing.as_ref().is_some_and(|session| {
            matches!(session.status.as_str(), "working" | "blocked" | "unknown")
        }) {
            return Ok(WakeupOutcome::Skipped);
        }
        verify_session_profile(state, candidate, existing.as_ref(), launch.profile.as_ref())?;
        if launch.profile.is_some()
            && state
                .planning_mut()
                .profiled_work
                .insert(candidate.work_id.clone())
        {
            lock.save_state(state).map_err(RunError::Store)?;
        }
        let (session, created_workspace) = herdr::prepare_session(
            ports.herdr,
            ports.git,
            candidate,
            batch,
            &launch,
            existing,
            forge_kind,
            cwd,
            state,
        )?;
        ci::verify_head(ports.forge, batch, state)?;
        let Some(session) = herdr::verify_ready_for_submit(
            ports.herdr,
            ports.git,
            state,
            candidate,
            session,
            forge_kind,
            repo.as_str(),
            &launch.branch,
            ci.as_ref(),
        ) else {
            return Ok(WakeupOutcome::Skipped);
        };
        recovery::stamp_launch_origin_context(state, candidate, entry)?;
        let prompt = herdr::record_launch(
            lock,
            state,
            candidate,
            batch,
            &snapshot,
            &session,
            launch,
            created_workspace,
        );

        Self::submit(
            ports.herdr,
            lock,
            state,
            candidate,
            &session,
            &prompt,
            &batch.evaluated_at,
            ci,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "submission atomically commits launch intent, circuit probe state and CI counters"
    )]
    fn submit(
        herdr_port: &dyn HerdrControlPort,
        lock: &RunLock,
        state: &mut MachineState,
        candidate: &Candidate,
        session: &Session,
        prompt: &str,
        now: &Timestamp,
        ci: Option<ci::CiFixContext>,
    ) -> Result<WakeupOutcome, RunError> {
        let execution = state
            .planning_mut()
            .executions
            .get_mut(&candidate.work_id)
            .ok_or_else(|| error("missing launch intent"))?;
        execution.terminal_id.clone_from(&session.terminal_id);
        execution.before_seq = session.state_change_seq;
        execution.before_completion = session.completion_seq;
        execution.submitted = true;
        let probe_pool = execution
            .profile
            .as_ref()
            .map(|profile| profile.definition.provider_pool.clone())
            .or_else(|| {
                super::provider_circuits::infer_pool_from_agent_kind(session.agent.as_deref())
            });
        if let Some(pool) = probe_pool.as_deref() {
            super::provider_circuits::activate_probe_if_due(state, pool, &candidate.work_id, now)?;
        }
        if let Some(ci_fix) = ci {
            state.planning_mut().ci_failures.insert(ci_fix.fingerprint);
            let attempts = state
                .planning_mut()
                .ci_attempts
                .entry(ci_fix.pr_key)
                .or_default();
            *attempts = attempts.saturating_add(1);
        }
        let execution = state
            .planning()
            .executions
            .get(&candidate.work_id)
            .ok_or_else(|| error("missing execution"))?;
        let visit = format!(
            "{}:{}:{}",
            candidate.work_id, execution.workflow, execution.step
        );
        let visits = state.planning_mut().step_visits.entry(visit).or_default();
        *visits = visits.saturating_add(1);
        recovery::record_submission(state, &candidate.id)?;
        lock.save_state(state).map_err(RunError::Store)?;
        herdr_port
            .prompt_agent(&session.pane_id, prompt)
            .map_err(error)?;
        let execution = state
            .planning_mut()
            .executions
            .get_mut(&candidate.work_id)
            .ok_or_else(|| error("missing execution"))?;
        let snapshot = herdr_port.snapshot().map_err(error)?;
        let observed = herdr::session(&snapshot, &session.terminal_id);
        if !observed.is_some_and(|session| session.started(execution)) {
            return Err(error(
                "prompt accepted without an effective agent start; start remains unverified",
            ));
        }
        execution.verified = true;
        recovery::verify_submission(state, &candidate.id)?;
        lock.save_state(state).map_err(RunError::Store)?;
        Ok(WakeupOutcome::Sent)
    }
}

impl<C: DispatchCommand> WakeupDispatcher for WorkflowDispatcher<C> {
    fn uses_webhook_for_planned_dispatch(&self) -> bool {
        false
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
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr_port = HerdrCliAdapter { commands: &bridge };
        let snapshot = herdr_port.snapshot().map_err(error)?;
        Ok(finish_alerts::recheck_from_dispatch_snapshot(
            decision, state, &snapshot,
        ))
    }

    fn recover(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr_port = HerdrCliAdapter { commands: &bridge };
        recovery::recover(
            &herdr_port,
            lock,
            state,
            now,
            self.config.completion_confirm_secs,
        )?;
        recovery::silence_waits(&self.config, state, now)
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
        let super::planning::DispatchTarget::Launch(planned) =
            super::planning::select_dispatch_target(
                &batch.route,
                selection,
                policy,
                state,
                &candidate,
                &batch.evaluated_at,
            )
        else {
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
        self.launch(lock, state, batch, &candidate, planned.as_ref())
            .map(|outcome| (outcome, None))
    }
}
