mod ci;
mod command;
mod herdr;
mod model;
mod notifications;
mod policy;
pub(super) use notifications::{NotificationDispatch, is_notification, notify};
mod recovery;
pub(in crate::run) use recovery::prune_bindings;
use recovery::verify_session_profile;
mod workflow;
pub(super) use workflow::profile_selection_for_candidate;

pub use ci::{FailureClass, classify_failure};
pub use command::{CommandRunnerBridge, DispatchCommand, SystemDispatchCommand};
pub use model::{DispatchConfig, Execution, Session};

use agent_supervisor_config::{Action, ResolvedProfile};
use agent_supervisor_domain::Timestamp;
use agent_supervisor_forge::dispatch::{DispatchForgePort, GithubDispatchAdapter};
use agent_supervisor_planning::{Candidate, RepositoryPolicy};
use agent_supervisor_process::{
    git::{GitDispatchPort, JsonGitAdapter},
    herdr::{AgentStartRequest, HerdrCliAdapter, HerdrControlPort, HerdrSnapshot},
    route::Agent,
};
use agent_supervisor_store::store::{DecisionRecord, MachineState, RunLock};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome},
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
        let (repo, cwd) = self.resolve_checkout(candidate)?;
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
        if state
            .planning()
            .executions
            .get(&candidate.work_id)
            .is_some_and(|execution| {
                execution.terminal_id == session.terminal_id
                    && execution.submitted
                    && !execution.verified
            })
            && !candidate.resume_authorized
        {
            return Ok(WakeupOutcome::Skipped);
        }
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

    fn resolve_checkout<'a, 'b>(
        &'a self,
        candidate: &'b Candidate,
    ) -> Result<
        (
            &'b agent_supervisor_domain::RepositoryId,
            &'a std::path::Path,
        ),
        RunError,
    > {
        let repo = candidate
            .repository
            .as_ref()
            .ok_or_else(|| error("missing repository"))?;
        let cwd = self
            .config
            .repositories
            .get(repo)
            .ok_or_else(|| error("repository has no trusted checkout"))?;
        if !cwd.is_absolute() {
            return Err(error("trusted checkout path must be absolute"));
        }
        Ok((repo, cwd.as_path()))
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
            return Self::start_agent(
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
                    Self::start_agent(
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

    fn start_agent(
        herdr_port: &dyn HerdrControlPort,
        candidate: &Candidate,
        batch: &WakeupBatch,
        session: &Session,
        profile: Option<&ResolvedProfile>,
    ) -> Result<Session, RunError> {
        let kind = if let Some(profile) = profile {
            profile.definition.harness.as_str()
        } else {
            match batch.route.agent {
                Agent::Codex => "codex",
                Agent::Agy => "agy",
                Agent::Grok => "cursor",
                Agent::None => return Err(error("no eligible agent")),
            }
        };
        if session.agent.as_deref().is_some_and(|agent| agent != kind) {
            return Err(error(
                "existing session uses a different agent; quota must be verified for that agent",
            ));
        }
        if session.agent.is_none() {
            let name = herdr::agent_name(&candidate.id);
            herdr_port
                .start_agent(&AgentStartRequest {
                    name: &name,
                    kind,
                    pane_id: &session.pane_id,
                    model: profile.map(|profile| profile.definition.model.as_str()),
                    settings: profile.and_then(|profile| profile.definition.settings.as_deref()),
                })
                .map_err(error)?;
        }
        let snapshot = herdr_port.snapshot().map_err(error)?;
        let session = herdr::session(&snapshot, &session.terminal_id)
            .ok_or_else(|| error("agent start has no observable session"))?;
        if profile.is_some() && session.agent.as_deref() != Some(kind) {
            return Err(error("profile harness start could not be verified"));
        }
        if !matches!(session.status.as_str(), "idle" | "done") {
            return Err(error("session is not ready for a controlled prompt"));
        }
        Ok(session)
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
        ci: Option<(String, String)>,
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
        if let Some((pr, fingerprint)) = ci {
            state.planning_mut().ci_failures.insert(fingerprint);
            let attempts = state.planning_mut().ci_attempts.entry(pr).or_default();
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

    fn recover(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        let bridge = CommandRunnerBridge(&self.commands);
        let herdr_port = HerdrCliAdapter { commands: &bridge };
        recovery::recover(&herdr_port, lock, state, now)?;
        workflow::silence_waits(&self.config, state, now)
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
                profile_selection_for_candidate(
                    resolution,
                    candidate,
                    batch.decisions.first(),
                    state,
                )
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
