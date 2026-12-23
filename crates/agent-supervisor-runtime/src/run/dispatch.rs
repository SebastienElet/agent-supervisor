mod ci;
mod command;
mod herdr;
mod model;
mod notifications;
mod policy;
pub(super) use notifications::{is_notification, notify};
mod recovery;
pub(in crate::run) use recovery::prune_bindings;
mod workflow;
pub(super) use workflow::profile_selection_for_candidate;

pub use ci::{FailureClass, classify_failure};
pub use command::{DispatchCommand, SystemDispatchCommand};
pub use model::{DispatchConfig, Execution, Session};

use agent_supervisor_config::{Action, ResolvedProfile};
use agent_supervisor_domain::{NonEmptyText, Timestamp};
use agent_supervisor_planning::{Candidate, CandidateKind, RepositoryPolicy};
use agent_supervisor_process::route::Agent;
use agent_supervisor_store::store::{DecisionStatus, MachineState, RunLock};
use agent_supervisor_webhook::WebhookDelivery;

use crate::{
    plan::PlanPolicy,
    run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome},
};
use command::args;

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

fn verify_session_profile(
    state: &MachineState,
    candidate: &Candidate,
    existing: Option<&Session>,
    profile: Option<&ResolvedProfile>,
) -> Result<(), RunError> {
    let Some(session) = existing.filter(|session| session.agent.is_some()) else {
        return Ok(());
    };
    let previous = state.planning().executions.get(&candidate.work_id);
    let original = previous.filter(|execution| execution.terminal_id == session.terminal_id);
    if (profile.is_some()
        || previous.is_some_and(|execution| execution.profile.is_some())
        || state.planning().profiled_work.contains(&candidate.work_id))
        && original.is_none_or(|execution| execution.profile.as_ref() != profile)
    {
        return Err(error(
            "existing session profile is incompatible or unverified; human review required",
        ));
    }
    Ok(())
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
        let prior_snapshot = if state.planning().executions.contains_key(&candidate.work_id) {
            let snapshot = herdr::snapshot(&self.commands)?;
            recovery::prune(state, &batch.evaluated_at, |terminal| {
                herdr::session(&snapshot, terminal).is_some()
            })?;
            Some(snapshot)
        } else {
            None
        };
        let launch = workflow::resolve(
            &self.config,
            &self.commands,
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
        let ci = match self.ci_gate(batch, candidate, state)? {
            ci::CiGate::Skip => return Ok(WakeupOutcome::Skipped),
            ci::CiGate::Launch(ci) => ci,
        };
        if !herdr::repository_matches(&self.commands, &cwd.to_string_lossy(), repo.as_str())? {
            return Err(error(
                "trusted checkout origin does not match the candidate repository",
            ));
        }
        let snapshot = prior_snapshot.map_or_else(|| herdr::snapshot(&self.commands), Ok)?;
        let existing = herdr::find(&self.commands, &snapshot, candidate, &launch.branch)?;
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
        let session = self.prepare_session(candidate, batch, &launch, existing, cwd, state)?;
        ci::verify_head(&self.commands, batch, state)?;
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
            profile: launch.profile.clone(),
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

        self.submit(lock, state, candidate, &session, &launch.prompt, ci)
    }

    fn prepare_session(
        &self,
        candidate: &Candidate,
        batch: &WakeupBatch,
        launch: &workflow::Launch,
        existing: Option<Session>,
        cwd: &std::path::Path,
        state: &MachineState,
    ) -> Result<Session, RunError> {
        if let Some(session) = existing {
            return self.start_agent(candidate, batch, &session, launch.profile.as_ref());
        }
        let open = herdr::worktree_exists(&self.commands, cwd, &launch.branch)?;
        let mut operation = args(&[
            "worktree",
            if open { "open" } else { "create" },
            "--cwd",
            &cwd.to_string_lossy(),
            "--branch",
            &launch.branch,
            "--label",
            herdr::workspace_label(&candidate.work_id),
            "--no-focus",
        ]);
        if let Some(base) = ci::pull_request(batch, state)
            .map(|pr| pr.head_sha().as_str())
            .filter(|_| !open)
        {
            operation.extend(args(&["--base", base]));
        }
        let prepared = self.commands.run("herdr", &operation)?;
        let workspace = herdr::prepared_workspace(&prepared, open)?;
        let session = herdr::prepared_session(&self.commands, &prepared, candidate, &launch.branch)
            .and_then(|session| {
                verify_session_profile(state, candidate, Some(&session), launch.profile.as_ref())?;
                self.start_agent(candidate, batch, &session, launch.profile.as_ref())
            });
        if open {
            return session;
        }
        session.map_err(
            |failure| match herdr::remove_workspace(&self.commands, &workspace) {
                Ok(()) => failure,
                Err(cleanup) => error(format!(
                    "{failure}. Cleanup of {workspace} failed: {cleanup}"
                )),
            },
        )
    }

    fn start_agent(
        &self,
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
            let mut arguments = args(&[
                "agent",
                "start",
                &herdr::agent_name(&candidate.id),
                "--kind",
                kind,
                "--pane",
                &session.pane_id,
                "--timeout",
                "10000",
            ]);
            if let Some(profile) = profile {
                arguments.extend(args(&["--", "--model", &profile.definition.model]));
                if let Some(settings) = &profile.definition.settings {
                    arguments.extend(args(&["--settings", &settings.to_string_lossy()]));
                }
            }
            self.commands.run("herdr", &arguments)?;
        }
        let session = herdr::session(&herdr::snapshot(&self.commands)?, &session.terminal_id)
            .ok_or_else(|| error("agent start has no observable session"))?;
        if profile.is_some() && session.agent.as_deref() != Some(kind) {
            return Err(error("profile harness start could not be verified"));
        }
        if !matches!(session.status.as_str(), "idle" | "done") {
            return Err(error("session is not ready for a controlled prompt"));
        }
        Ok(session)
    }

    fn submit(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        candidate: &Candidate,
        session: &Session,
        prompt: &str,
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
        self.commands.run(
            "herdr",
            &args(&[
                "agent",
                "prompt",
                &session.pane_id,
                prompt,
                "--wait",
                "--until",
                "working",
                "--until",
                "blocked",
                "--timeout",
                "10000",
            ]),
        )?;
        let execution = state
            .planning_mut()
            .executions
            .get_mut(&candidate.work_id)
            .ok_or_else(|| error("missing execution"))?;
        let observed = herdr::session(&herdr::snapshot(&self.commands)?, &session.terminal_id);
        if !observed.is_some_and(|session| session.started(execution)) {
            return Err(error(
                "prompt accepted without an effective agent start; start remains unverified",
            ));
        }
        execution.verified = true;
        lock.save_state(state).map_err(RunError::Store)?;
        Ok(WakeupOutcome::Sent)
    }
    fn ci_gate(
        &self,
        batch: &WakeupBatch,
        candidate: &Candidate,
        state: &mut MachineState,
    ) -> Result<ci::CiGate, RunError> {
        if candidate.kind == CandidateKind::CiFix {
            let (pr, fingerprint, class) = ci::inspect(&self.commands, batch, state)?;
            if state.planning().ci_failures.contains(&fingerprint) {
                return Ok(ci::CiGate::Skip);
            }
            let attempts = state.planning().ci_attempts.get(&pr).copied().unwrap_or(0);
            let message = match class {
                FailureClass::Infrastructure => Some(
                    "External outage or transient infrastructure failure; no code fix launched",
                ),
                FailureClass::Unknown => {
                    Some("CI failure cause is unknown; human diagnosis required")
                }
                FailureClass::Code if attempts >= 2 => {
                    Some("Two CI fix attempts exhausted; human intervention required")
                }
                FailureClass::Code => None,
            };
            if let Some(message) = message {
                recovery::alert(
                    state,
                    &batch.decisions,
                    "ci_intervention",
                    message,
                    &batch.evaluated_at,
                )?;
                state.planning_mut().ci_failures.insert(fingerprint);
                for decision in &batch.decisions {
                    if state
                        .active_decision(decision.id())
                        .is_some_and(|decision| decision.status() == DecisionStatus::Pending)
                    {
                        state
                            .mark_decision_obsolete(
                                decision.id(),
                                batch.evaluated_at.clone(),
                                NonEmptyText::parse(message).map_err(RunError::Validation)?,
                            )
                            .map_err(RunError::Store)?;
                    }
                }
                return Ok(ci::CiGate::Skip);
            }
            Ok(ci::CiGate::Launch(Some((pr, fingerprint))))
        } else {
            Ok(ci::CiGate::Launch(None))
        }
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

    fn recover(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        now: &Timestamp,
    ) -> Result<(), RunError> {
        recovery::recover(&self.commands, lock, state, now)?;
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
        let (planned, quota) = selection.map_or_else(
            || (None, super::planning::quota(&batch.route)),
            |selection| {
                let resolved = super::planning::resolve_profile_route(&batch.route, selection);
                (resolved.profile, resolved.quota_used_percent)
            },
        );
        if let Some(execution) = state
            .planning()
            .executions
            .get(&candidate.work_id)
            .filter(|execution| execution.decision_id == candidate.id)
            && execution.profile.as_ref() != planned.as_ref()
        {
            return Err(error("reserved profile changed; human review required"));
        }
        if quota.is_none_or(|usage| !(0.0..85.0).contains(&usage)) {
            return Ok((WakeupOutcome::Skipped, None));
        }
        self.launch(lock, state, batch, candidate, planned.as_ref())
            .map(|outcome| (outcome, None))
    }
}
