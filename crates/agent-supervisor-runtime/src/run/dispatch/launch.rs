use std::collections::BTreeSet;

use agent_supervisor_config::{Action, ResolvedProfile, WorkflowForge};
use agent_supervisor_domain::{Forge, HerdrRuntime, PartialError, RepositoryId};
use agent_supervisor_forge::dispatch::{
    BitbucketDispatchAdapter, DispatchForgePort, GithubDispatchAdapter, LinearDispatchAdapter,
};
use agent_supervisor_planning::{Candidate, CandidateKind, StepTrigger};
use agent_supervisor_process::{
    git::JsonGitAdapter,
    herdr::{HerdrCliAdapter, HerdrControlPort, HerdrCoreControlAdapter, StartedAgent},
};
use agent_supervisor_store::{
    cleanup::{SessionCleanup, WorkspaceLaunch},
    store::{MachineState, RunLock},
};

use super::{
    CommandRunnerBridge, DispatchCommand, DispatchPorts, DispatchRepository, WorkflowDispatcher,
    ci, error, herdr,
    recovery::{
        self, park_decision_for_human, park_decision_for_human_with_collision,
        park_incompatible_session_profile, session_profile_compatible,
    },
    workflow,
};
use crate::run::{RunError, WakeupBatch, WakeupOutcome};

fn restore_pre_launch_state(
    state: &mut MachineState,
    pre_launch_state: MachineState,
    preserve_profiled_work: bool,
    work_id: &str,
) {
    let retain_profiled =
        preserve_profiled_work && state.planning().profiled_work.contains(work_id);
    *state = pre_launch_state;
    if retain_profiled {
        state
            .planning_mut()
            .profiled_work
            .insert(work_id.to_owned());
    }
}

fn apply_spawned_workspace_launch(
    workspace_launch: Option<WorkspaceLaunch>,
    spawned: Option<&StartedAgent>,
    candidate: &Candidate,
    forge: Forge,
    branch: &str,
    runtime: HerdrRuntime,
) -> Option<WorkspaceLaunch> {
    let Some(spawned) = spawned else {
        return workspace_launch;
    };
    let mut launch = workspace_launch.or_else(|| {
        Some(WorkspaceLaunch {
            workspace: spawned.workspace_id.clone(),
            root_pane: spawned.pane_id.clone(),
            checkout: spawned.checkout_path.clone()?,
            legacy_agent_name: None,
            repository: candidate.repository.clone()?,
            forge,
            branch: branch.to_owned(),
            runtime,
        })
    })?;
    launch.workspace = spawned.workspace_id.clone();
    launch.root_pane = spawned.pane_id.clone();
    if let Some(path) = &spawned.checkout_path {
        launch.checkout.clone_from(path);
    }
    launch.runtime = runtime;
    Some(launch)
}

fn record_preserved_live_cleanup(
    state: &mut MachineState,
    candidate: &Candidate,
    spawned: &StartedAgent,
    workspace_launch: Option<WorkspaceLaunch>,
    forge: Forge,
    branch: &str,
    runtime: HerdrRuntime,
) {
    let resolved = apply_spawned_workspace_launch(
        workspace_launch,
        Some(spawned),
        candidate,
        forge,
        branch,
        runtime,
    );
    let terminal_key = spawned.terminal_id.as_str().to_owned();
    let entry = state
        .planning_mut()
        .session_cleanups
        .entry(terminal_key)
        .or_insert_with(|| SessionCleanup::new(candidate.work_id.clone(), resolved.clone()));
    if entry.work_id == candidate.work_id && entry.launch.is_none() {
        entry.launch = resolved;
        entry.legacy_recovery_blocked = entry.launch.is_none();
    }
}

impl<C: DispatchCommand> WorkflowDispatcher<C> {
    pub(super) fn launch(
        &self,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        planned: Option<&ResolvedProfile>,
        diagnostics: &mut Vec<PartialError>,
    ) -> Result<WakeupOutcome, RunError> {
        let (repo, entry) = workflow::resolve_checkout(&self.config, candidate)?;
        let bridge = CommandRunnerBridge(&self.commands);
        let runtime = state
            .planning()
            .executions
            .get(&candidate.work_id)
            .map_or(entry.herdr_runtime, |exec| exec.runtime);
        let tui_herdr = HerdrCliAdapter { commands: &bridge };
        let core_herdr = HerdrCoreControlAdapter::new(&bridge);
        let herdr_port: &dyn HerdrControlPort = match runtime {
            HerdrRuntime::Tui => &tui_herdr,
            HerdrRuntime::Core => &core_herdr,
        };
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
            herdr: herdr_port,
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
        self.launch_with_ports(
            ports,
            repo,
            entry,
            lock,
            state,
            batch,
            candidate,
            planned,
            diagnostics,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "launch validates checkout, workflow, provider and session before direct submission"
    )]
    fn launch_with_ports(
        &self,
        ports: DispatchPorts<'_>,
        repo: &RepositoryId,
        entry: &DispatchRepository,
        lock: &RunLock,
        state: &mut MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        planned: Option<&ResolvedProfile>,
        diagnostics: &mut Vec<PartialError>,
    ) -> Result<WakeupOutcome, RunError> {
        let cwd = entry.checkout.as_path();
        let forge_kind = Forge::from(entry.forge);
        let prior_snapshot = if state.planning().executions.contains_key(&candidate.work_id) {
            let snapshot = ports.herdr.snapshot().map_err(error)?;
            recovery::prune_dispatch_snapshot(
                state,
                &snapshot,
                &batch.evaluated_at,
                ports.herdr.runtime(),
            )?;
            Some(snapshot)
        } else {
            None
        };
        let (launch, resolved) = match workflow::resolve(
            &self.config,
            ports,
            batch,
            candidate,
            state,
            planned,
            lock.paths().root(),
        )? {
            workflow::ResolveOutcome::Ready(ready) => *ready,
            workflow::ResolveOutcome::Skip => return Ok(WakeupOutcome::Skipped),
            workflow::ResolveOutcome::PrHeadChanged(live_head) => {
                if let Some(pr) = ci::pull_request(batch, state) {
                    super::record_pr_head_changed_diagnostic(diagnostics, pr, Some(&live_head))?;
                }
                return Ok(WakeupOutcome::Skipped);
            }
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
            ci::CiGate::PrHeadChanged(live_head) => {
                if let Some(pr) = ci::pull_request(batch, state) {
                    super::record_pr_head_changed_diagnostic(diagnostics, pr, Some(&live_head))?;
                }
                return Ok(WakeupOutcome::Skipped);
            }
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
        let snapshot = match prior_snapshot {
            Some(snapshot) => snapshot,
            None => ports.herdr.snapshot().map_err(error)?,
        };
        let found = herdr::find(
            ports.git,
            cwd,
            &snapshot,
            candidate,
            forge_kind,
            &launch.branch,
            diagnostics,
        )?;
        let existing = found.session;
        let existing_branch = found.branch;
        if existing.as_ref().is_some_and(|session| {
            !session.managed || ["working", "blocked", "unknown"].contains(&session.status.as_str())
        }) {
            return Ok(WakeupOutcome::Skipped);
        }
        if self.issue_branch_already_published(
            state,
            batch,
            candidate,
            forge_kind,
            repo,
            &launch.branch,
        )? {
            return Ok(WakeupOutcome::Skipped);
        }
        if !session_profile_compatible(state, candidate, existing.as_ref(), launch.profile.as_ref())
        {
            return park_incompatible_session_profile(lock, state, batch, candidate);
        }
        let expected_local_head = ci
            .as_ref()
            .map(|fix| fix.expected_head.clone())
            .or_else(|| {
                (candidate.kind == CandidateKind::Review)
                    .then(|| ci::pull_request(batch, state).map(|pr| pr.head_sha().clone()))
                    .flatten()
            });
        let mut prepared = match herdr::prepare_workspace(
            ports.herdr,
            ports.git,
            &snapshot,
            candidate,
            batch,
            &launch,
            existing.map(|session| {
                let branch = existing_branch.unwrap_or_else(|| launch.branch.clone());
                (session, branch)
            }),
            forge_kind,
            cwd,
            state,
            expected_local_head.as_ref(),
            diagnostics,
        )? {
            herdr::WorkspacePreparation::Ready(prepared) => prepared,
            herdr::WorkspacePreparation::IncompatibleProfile => {
                return park_incompatible_session_profile(lock, state, batch, candidate);
            }
            herdr::WorkspacePreparation::Skip => {
                return Ok(WakeupOutcome::Skipped);
            }
            herdr::WorkspacePreparation::DeferRemoteHeadMoved(live_head) => {
                if let Some(pr) = ci::pull_request(batch, state) {
                    super::record_pr_head_changed_diagnostic(diagnostics, pr, Some(&live_head))?;
                }
                return Ok(WakeupOutcome::Skipped);
            }
            herdr::WorkspacePreparation::SkipWithBackoff => {
                crate::run::delivery::schedule_dispatch_backoff(
                    state,
                    &candidate.id,
                    &batch.evaluated_at,
                )?;
                lock.save_state(state).map_err(RunError::Store)?;
                return Ok(WakeupOutcome::Skipped);
            }
            herdr::WorkspacePreparation::ParkForHuman { reason, collision } => {
                return park_decision_for_human_with_collision(
                    lock,
                    state,
                    batch,
                    candidate,
                    &reason,
                    collision.as_ref(),
                );
            }
        };
        let pre_launch_state = state.clone();
        let started = match herdr::verify_and_start_session(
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
            herdr::VerifyStartOutcome::Ready(started) => started,
            herdr::VerifyStartOutcome::Skipped => return Ok(WakeupOutcome::Skipped),
            herdr::VerifyStartOutcome::PrHeadChanged(live_head) => {
                if let Some(pr) = ci::pull_request(batch, state) {
                    super::record_pr_head_changed_diagnostic(diagnostics, pr, Some(&live_head))?;
                }
                return Ok(WakeupOutcome::Skipped);
            }
            herdr::VerifyStartOutcome::ParkForHuman(reason) => {
                restore_pre_launch_state(
                    state,
                    pre_launch_state,
                    prepared.ephemeral_workspace().is_none(),
                    &candidate.work_id,
                );
                return park_decision_for_human(lock, state, batch, candidate, &reason);
            }
            herdr::VerifyStartOutcome::ParkForHumanLive { started, reason } => {
                restore_pre_launch_state(state, pre_launch_state, true, &candidate.work_id);
                record_preserved_live_cleanup(
                    state,
                    candidate,
                    &started,
                    prepared.workspace_launch.take(),
                    forge_kind,
                    &launch.branch,
                    ports.herdr.runtime(),
                );
                return park_decision_for_human(lock, state, batch, candidate, &reason);
            }
        };
        let workspace_launch = apply_spawned_workspace_launch(
            prepared.workspace_launch.take(),
            started.spawned.as_ref(),
            candidate,
            forge_kind,
            &launch.branch,
            ports.herdr.runtime(),
        );
        recovery::stamp_launch_origin_context(state, candidate, entry)?;
        let prompt = herdr::record_launch(
            state,
            candidate,
            &started.session,
            launch,
            workspace_launch.clone(),
            ports.herdr.runtime(),
        );

        match Self::submit(
            ports.herdr,
            lock,
            state,
            candidate,
            &started,
            &prompt,
            cwd,
            &batch.evaluated_at,
            ci,
        )? {
            super::SubmitOutcome::Delivered(outcome) => Ok(outcome),
            super::SubmitOutcome::StartNotReady(reason) => {
                restore_pre_launch_state(
                    state,
                    pre_launch_state,
                    prepared.ephemeral_workspace().is_none() || started.spawned.is_some(),
                    &candidate.work_id,
                );
                let reason = if ports.herdr.runtime().is_core()
                    && let Some(spawned) = started.spawned.as_ref()
                {
                    record_preserved_live_cleanup(
                        state,
                        candidate,
                        spawned,
                        workspace_launch,
                        forge_kind,
                        "",
                        HerdrRuntime::Core,
                    );
                    reason
                } else {
                    herdr::cleanup_ephemeral_for_parked_start(ports.herdr, &prepared, reason)
                };
                park_decision_for_human(lock, state, batch, candidate, &reason)
            }
        }
    }

    fn issue_branch_already_published(
        &self,
        state: &MachineState,
        batch: &WakeupBatch,
        candidate: &Candidate,
        forge_kind: Forge,
        repo: &RepositoryId,
        launch_branch: &str,
    ) -> Result<bool, RunError> {
        let previously_started = candidate.issue
            && candidate.trigger != StepTrigger::PostMergeValidation
            && forge_kind == Forge::Github
            && !candidate.resume_authorized
            && batch.decisions.first().is_some_and(|decision| {
                state.history().iter().any(|previous| {
                    previous.kind().as_str() == crate::run::evaluate::KIND_ISSUE_START
                        && previous
                            .event_ids()
                            .iter()
                            .any(|event| decision.event_ids().contains(event))
                })
            });
        if !previously_started {
            return Ok(false);
        }
        let github = GithubDispatchAdapter {
            commands: &CommandRunnerBridge(&self.commands),
        };
        let mut branches = BTreeSet::from([launch_branch]);
        branches.extend(
            state
                .planning()
                .session_cleanups
                .values()
                .filter(|record| record.work_id == candidate.work_id)
                .filter_map(|record| record.launch.as_ref().map(|launch| launch.branch.as_str())),
        );
        for branch in branches {
            if github.branch_is_published(repo, branch).map_err(error)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
