mod ci;
mod command;
mod herdr;
mod model;
mod notifications;
mod policy;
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
pub use model::{DispatchConfig, Execution, Session};

use agent_supervisor_config::{Action, ResolvedProfile};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_forge::dispatch::{DispatchForgePort, GithubDispatchAdapter};
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_process::{
    git::{GitDispatchPort, JsonGitAdapter},
    herdr::{HerdrCliAdapter, HerdrControlPort, HerdrSnapshot},
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunLock};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{CiInterventionAction, RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome},
    webhook::WebhookRouteTarget,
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
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr_port = HerdrCliAdapter { commands: &bridge };
        let git_port = JsonGitAdapter { commands: &bridge };
        let forge_port = GithubDispatchAdapter { commands: &bridge };
        let ports = DispatchPorts {
            herdr: &herdr_port,
            git: &git_port,
            forge: &forge_port,
        };
        self.launch_with_ports(ports, lock, state, batch, candidate, planned)
    }

    fn launch_with_ports(
        &self,
        ports: DispatchPorts<'_>,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        planned: Option<&ResolvedProfile>,
    ) -> Result<WakeupOutcome, RunError> {
        let (repo, cwd) = workflow::resolve_checkout(&self.config, candidate)?;
        let prior_snapshot = if state.planning().executions.contains_key(&candidate.work_id) {
            let snapshot = ports.herdr.snapshot().map_err(error)?;
            recovery::prune(state, &batch.evaluated_at, |terminal| {
                herdr::session(&snapshot, terminal).is_some()
            })?;
            Some(snapshot)
        } else {
            None
        };
        let launch =
            workflow::resolve(&self.config, ports.forge, batch, candidate, state, planned)?;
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
            .repository_matches(&cwd.to_string_lossy(), repo.as_str())
            .map_err(error)?
        {
            return Err(error(
                "trusted checkout origin does not match the candidate repository",
            ));
        }
        let snapshot = prior_snapshot.map_or_else(|| ports.herdr.snapshot().map_err(error), Ok)?;
        let existing = herdr::find(ports.git, &snapshot, candidate, &launch.branch)?;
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
        let session =
            Self::prepare_session(ports, candidate, batch, &launch, existing, cwd, state)?;
        ci::verify_head(ports.forge, batch, state)?;
        let Some(session) = Self::verify_ready_for_submit(
            ports,
            state,
            candidate,
            session,
            repo.as_str(),
            &launch,
            ci.as_ref(),
        ) else {
            return Ok(WakeupOutcome::Skipped);
        };
        let execution = Execution {
            profile: launch.profile,
            decision_id: candidate.id.clone(),
            workflow: launch.workflow,
            step: launch.step,
            terminal_id: session.terminal_id.clone(),
            before_seq: 0,
            before_completion: None,
            submitted: false,
            verified: false,
            expects_pr: launch.definition.next.contains_key("pr_opened"),
        };
        state
            .planning_mut()
            .executions
            .insert(candidate.work_id.clone(), execution);

        Self::submit(
            ports.herdr,
            lock,
            state,
            candidate,
            &session,
            &launch.prompt,
            &batch.evaluated_at,
            ci,
        )
    }

    fn verify_ready_for_submit(
        ports: DispatchPorts<'_>,
        state: &MachineState,
        candidate: &Candidate,
        session: Session,
        repo: &str,
        launch: &workflow::Launch,
        ci: Option<&ci::CiFixContext>,
    ) -> Option<Session> {
        if recovery::has_unverified_submission(state, candidate, &session.terminal_id)
            && !candidate.resume_authorized
        {
            return None;
        }
        match ci {
            Some(ci_fix) => ci::verify_local_checkout(
                ports.herdr,
                ports.git,
                &session,
                repo,
                &launch.branch,
                &ci_fix.expected_head,
            ),
            None => Some(session),
        }
    }

    fn prepare_session(
        ports: DispatchPorts<'_>,
        candidate: &Candidate,
        batch: &WakeupBatch,
        launch: &workflow::Launch,
        existing: Option<Session>,
        cwd: &std::path::Path,
        state: &MachineState,
    ) -> Result<Session, RunError> {
        if let Some(session) = existing {
            return herdr::start_agent(
                ports.herdr,
                candidate,
                batch,
                &session,
                launch.profile.as_ref(),
            );
        }
        let open = ports
            .git
            .worktree_exists(cwd, &launch.branch)
            .map_err(error)?;
        let base = ci::pull_request(batch, state)
            .map(|pr| pr.head_sha().as_str())
            .filter(|_| !open);
        let prepared = ports
            .herdr
            .prepare_worktree(
                open,
                cwd,
                &launch.branch,
                herdr::workspace_label(&candidate.work_id),
                base,
            )
            .map_err(error)?;
        let session =
            herdr::prepared_session(ports.herdr, ports.git, &prepared, candidate, &launch.branch)
                .and_then(|session| {
                    verify_session_profile(
                        state,
                        candidate,
                        Some(&session),
                        launch.profile.as_ref(),
                    )?;
                    herdr::start_agent(
                        ports.herdr,
                        candidate,
                        batch,
                        &session,
                        launch.profile.as_ref(),
                    )
                });
        if open {
            return session;
        }
        session.map_err(
            |failure| match ports.herdr.remove_worktree(&prepared.workspace_id) {
                Ok(()) => failure,
                Err(cleanup) => error(format!(
                    "{failure}. Cleanup of {} failed: {cleanup}",
                    prepared.workspace_id
                )),
            },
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

    fn batch_limit(&self) -> usize {
        1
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
        let forge_port = GithubDispatchAdapter { commands: &bridge };
        ci::evaluate_intervention(
            &self.config,
            &forge_port,
            decision,
            state,
            herdr,
            policy,
            eligible,
        )
    }

    fn recover(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr_port = HerdrCliAdapter { commands: &bridge };
        recovery::recover(&herdr_port, lock, state, now)?;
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
                resolved_step_for_candidate(resolution, candidate, batch.decisions.first(), state)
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
                candidate,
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
        self.launch(lock, state, batch, candidate, planned.as_ref())
            .map(|outcome| (outcome, None))
    }
}
