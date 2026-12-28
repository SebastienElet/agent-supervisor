mod ci;
mod ci_logs;
mod command;
pub(super) use ci_logs::collect_new_log_partial_errors;
mod direct_review;
mod dispatcher;
pub(super) use direct_review::{
    is_delivered_direct_review, is_direct_review_continuation, is_review_verdict_wait,
};
mod finish_alerts;
mod herdr;
pub(crate) use herdr::{agent_name, legacy_workspace_label, workspace_label};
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
mod scope;
pub(super) use recovery::is_dispatch_human_wait;
pub(in crate::run) use recovery::prune_bindings;
use recovery::{
    park_decision_for_human, park_incompatible_session_profile, session_profile_compatible,
};
pub(super) use scope::{direct_review_step, planning_allows_pr};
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
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::{GitDispatchPort, JsonGitAdapter},
    herdr::{HerdrCliAdapter, HerdrControlPort},
};
use agent_supervisor_store::store::{MachineState, RunLock};

use crate::run::{RunError, WakeupBatch, WakeupDispatcher, WakeupOutcome};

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

    fn dispatch_review(
        &self,
        lock: &RunLock,
        state: &MachineState,
        batch: &WakeupBatch,
    ) -> Result<WakeupOutcome, RunError> {
        use agent_supervisor_config::Permission;
        use agent_supervisor_forge::Target;
        if lock.mode() != agent_supervisor_store::store::RunMode::Live {
            return Ok(WakeupOutcome::Skipped);
        }
        let Some(pr) = ci::pull_request(batch, state) else {
            return Ok(WakeupOutcome::Skipped);
        };
        let Some(entry) = self.config.entry(pr.repository()) else {
            return Ok(WakeupOutcome::Skipped);
        };
        let Some(bot) = entry.bot.clone() else {
            return Ok(WakeupOutcome::Skipped);
        };
        if Forge::from(entry.forge) != pr.forge() {
            return Ok(WakeupOutcome::Skipped);
        }
        let target = Target {
            context: entry.context.clone(),
            forge: entry.forge,
            repository: pr.repository().to_string(),
            number: pr.number().get(),
            bot,
        };
        let loaded = self.config.load_config()?;
        let resolved = loaded
            .resolve(
                &entry.context,
                entry.forge,
                pr.repository().as_str(),
                Some(&target.bot),
            )
            .map_err(|failure| error(failure.to_string()))?;
        if !resolved.exclude_destination_branches.is_empty() {
            let commands = CommandRunnerBridge(&self.commands);
            let github = GithubDispatchAdapter {
                commands: &commands,
            };
            let bitbucket = BitbucketDispatchAdapter {
                commands: &commands,
                context: Some(self.config.bkt_context.as_deref().unwrap_or(&entry.context)),
            };
            let forge: &dyn DispatchForgePort = match entry.forge {
                WorkflowForge::Github => &github,
                WorkflowForge::Bitbucket => &bitbucket,
            };
            let current = forge
                .view_pull_request(pr.repository(), pr.number().get())
                .map_err(error)?;
            if current.head_ref_oid.as_deref() != Some(pr.head_sha().as_str())
                || !scope::allows_target(
                    &resolved,
                    agent_supervisor_planning::CandidateKind::Review,
                    current.base_ref_name.as_deref(),
                    None,
                )
            {
                return Ok(WakeupOutcome::Skipped);
            }
        }
        let key = crate::review::review_key(&target);
        if let Some(progress) = state.planning().reviews.get(&key) {
            if progress.completed.contains(&Permission::Merge) {
                return Ok(WakeupOutcome::Sent);
            }
            if progress.intent.is_some()
                || progress.completed.contains(&Permission::Publish)
                    && progress
                        .evaluation
                        .as_ref()
                        .is_some_and(|eval| eval.head == *pr.head_sha() && eval.needs_fix)
            {
                return Ok(WakeupOutcome::Skipped);
            }
        }
        if crate::review::is_review_in_progress(lock.paths(), &target).map_err(error)? {
            return Ok(WakeupOutcome::Skipped);
        }
        let exe = std::env::current_exe()
            .map_err(|err| error(format!("cannot resolve supervisor executable: {err}")))?;
        let args = command::review_worker_args(&self.config, &target, lock.paths().root());
        self.commands
            .spawn_detached(&exe.to_string_lossy(), &args)?;
        Ok(WakeupOutcome::Skipped)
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
        let Some((launch, resolved)) = workflow::resolve(
            &self.config,
            ports.forge,
            ports.linear,
            batch,
            candidate,
            state,
            planned,
        )?
        else {
            return Ok(WakeupOutcome::Skipped);
        };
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
        let ci = match ci::gate(ports.forge, batch, candidate, state, &resolved)? {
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
        if candidate.issue
            && forge_kind == Forge::Github
            && !candidate.resume_authorized
            && batch.decisions.first().is_some_and(|decision| {
                state.history().iter().any(|previous| {
                    previous.kind().as_str() == crate::run::evaluate::KIND_ISSUE_START
                        && previous.event_ids().iter().any(|event| {
                            decision.event_ids().iter().any(|current| {
                                crate::control::work_key(event) == crate::control::work_key(current)
                            })
                        })
                })
            })
        {
            let github = GithubDispatchAdapter {
                commands: &CommandRunnerBridge(&self.commands),
            };
            let mut branches = std::collections::BTreeSet::from([launch.branch.as_str()]);
            branches.extend(
                state
                    .planning()
                    .session_cleanups
                    .values()
                    .filter(|record| record.work_id == candidate.work_id)
                    .filter_map(|record| {
                        record.launch.as_ref().map(|launch| launch.branch.as_str())
                    }),
            );
            for branch in branches {
                if github.branch_is_published(repo, branch).map_err(error)? {
                    return Ok(WakeupOutcome::Skipped);
                }
            }
        }
        if !session_profile_compatible(state, candidate, existing.as_ref(), launch.profile.as_ref())
        {
            return park_incompatible_session_profile(lock, state, batch, candidate);
        }
        let expected_local_head = ci
            .as_ref()
            .map(|fix| fix.expected_head.clone())
            .or_else(|| {
                (candidate.kind == agent_supervisor_planning::CandidateKind::Review)
                    .then(|| ci::pull_request(batch, state).map(|pr| pr.head_sha().clone()))
                    .flatten()
            });
        let prepared = match herdr::prepare_workspace(
            ports.herdr,
            ports.git,
            candidate,
            batch,
            &launch,
            existing,
            forge_kind,
            cwd,
            state,
            expected_local_head.as_ref(),
        )? {
            herdr::WorkspacePreparation::Ready(prepared) => prepared,
            herdr::WorkspacePreparation::IncompatibleProfile => {
                return park_incompatible_session_profile(lock, state, batch, candidate);
            }
            herdr::WorkspacePreparation::ParkForHuman(reason) => {
                return park_decision_for_human(lock, state, batch, candidate, &reason);
            }
            herdr::WorkspacePreparation::DeferRemoteHeadMoved => {
                return Ok(WakeupOutcome::Skipped);
            }
        };
        let session = match herdr::verify_and_start_session(
            ports,
            lock,
            state,
            batch,
            candidate,
            &prepared,
            forge_kind,
            repo.as_str(),
            &launch,
            &resolved,
            expected_local_head.as_ref(),
        )? {
            herdr::VerifyStartOutcome::Ready(session) => session,
            herdr::VerifyStartOutcome::Skipped => return Ok(WakeupOutcome::Skipped),
            herdr::VerifyStartOutcome::ParkForHuman(reason) => {
                return park_decision_for_human(lock, state, batch, candidate, &reason);
            }
        };
        let created_workspace = prepared.created_workspace;
        recovery::stamp_launch_origin_context(state, candidate, entry)?;
        let prompt = herdr::record_launch(
            state,
            candidate,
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
        if candidate.kind == agent_supervisor_planning::CandidateKind::Review {
            direct_review::record_attempt(state, candidate)?;
        }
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
