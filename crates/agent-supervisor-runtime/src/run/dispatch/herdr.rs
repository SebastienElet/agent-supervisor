mod checkout;
mod checkout_state;
mod lookup;
mod managed_worktree;
mod prepare;
mod start;
pub(super) use checkout::{CheckoutAlignment, align_existing_checkout, sanitize_reason_value};
pub(crate) use checkout_state::{WorkspaceCheckoutInspection, inspect_workspace_checkout};
use lookup::{PreparedSessionLookup, prepared_session};
pub(super) use lookup::{TerminalCheckoutLookup, find, terminal_checkout};
pub(super) use prepare::{WorkspacePreparation, prepare_workspace};
pub(super) use start::{
    StartedSession, VerifyStartOutcome, cleanup_ephemeral_for_parked_start, start_not_ready_reason,
    verify_and_start_session,
};

use std::{collections::BTreeSet, path::Path};

use agent_supervisor_config::ResolvedProfile;
use agent_supervisor_domain::{Forge, HerdrRuntime};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{
        AgentStartRequest, AgentStartResult, DispatchSession, DispatchSnapshot, HerdrControlError,
        HerdrControlPort, StartedAgent,
    },
    route::Agent,
};
use agent_supervisor_store::cleanup::WorkspaceLaunch;

use super::{Session, error};
use crate::{
    naming::{MAX_AGENT_NAME_START_ATTEMPTS, resolve_agent_name},
    run::{RunError, WakeupBatch},
};

pub(super) fn to_session(session: DispatchSession) -> Session {
    Session {
        terminal_id: session.terminal_id,
        pane_id: session.pane_id,
        agent: session.agent,
        status: session.status,
        state_change_seq: session.state_change_seq,
        completion_seq: session.completion_seq,
        managed: session.managed,
    }
}

pub(super) fn session(snapshot: &DispatchSnapshot, terminal: &str) -> Option<Session> {
    snapshot.session(terminal).map(to_session)
}

pub(super) fn session_status(
    snapshot: &DispatchSnapshot,
    terminal: &str,
) -> Option<agent_supervisor_domain::AgentStatus> {
    snapshot.session(terminal).map(|session| {
        session
            .status
            .parse::<agent_supervisor_domain::AgentStatus>()
            .unwrap_or(agent_supervisor_domain::AgentStatus::Unknown)
    })
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct StartAgentOptions<'a> {
    pub session_id: Option<&'a str>,
    pub append_system_prompt_file: Option<&'a Path>,
}

pub(super) fn workspace_checkout_for_terminal<'a>(
    snapshot: &'a DispatchSnapshot,
    terminal_id: &str,
) -> Option<&'a Path> {
    let workspace_id = snapshot
        .panes
        .iter()
        .find(|pane| pane.terminal_id.as_deref() == Some(terminal_id))
        .and_then(|pane| pane.workspace_id.as_deref())?;
    snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id.as_deref() == Some(workspace_id))
        .and_then(|workspace| workspace.checkout_path.as_deref())
        .map(Path::new)
}

pub(super) enum StartAgentOutcome {
    Ready {
        session: Session,
        spawned: Option<StartedAgent>,
    },
    NotReady(String),
    NotReadyLive {
        started: StartedAgent,
        reason: String,
    },
}

#[cfg(test)]
pub(crate) fn start_agent_with_unique_name(
    herdr_port: &dyn HerdrControlPort,
    work_id: &str,
    live_agent_names: &BTreeSet<String>,
    template: AgentStartRequest<'_>,
) -> Result<String, HerdrControlError> {
    start_agent_session_with_unique_name(herdr_port, work_id, live_agent_names, template)
        .map(|(name, _)| name)
}

pub(crate) fn start_agent_session_with_unique_name(
    herdr_port: &dyn HerdrControlPort,
    work_id: &str,
    live_agent_names: &BTreeSet<String>,
    template: AgentStartRequest<'_>,
) -> Result<(String, AgentStartResult), HerdrControlError> {
    let mut taken = live_agent_names.clone();
    let mut last_error = None;
    for _ in 0..MAX_AGENT_NAME_START_ATTEMPTS {
        let name = resolve_agent_name(work_id, taken.iter().map(String::as_str));
        let request = AgentStartRequest {
            name: &name,
            ..template
        };
        match herdr_port.start_agent_session(&request) {
            Ok(result) => return Ok((name, result)),
            Err(err) if err.is_agent_name_taken() => {
                taken.insert(name);
                last_error = Some(err);
            }
            Err(err) => return Err(err),
        }
    }
    Err(
        last_error.unwrap_or_else(|| HerdrControlError::CommandFailed {
            detail: String::new(),
        }),
    )
}

pub(super) fn start_agent(
    herdr_port: &dyn HerdrControlPort,
    candidate: &Candidate,
    batch: &WakeupBatch,
    session: &Session,
    profile: Option<&ResolvedProfile>,
    live_agent_names: &BTreeSet<String>,
    options: StartAgentOptions<'_>,
) -> Result<StartAgentOutcome, RunError> {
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
    let mut spawned = None;
    let mut target_terminal_id = session.terminal_id.clone();
    if session.agent.is_none() {
        match start_agent_session_with_unique_name(
            herdr_port,
            &candidate.work_id,
            live_agent_names,
            AgentStartRequest {
                name: "",
                kind,
                pane_id: &session.pane_id,
                model: profile.and_then(|profile| profile.definition.model.as_deref()),
                settings: profile.and_then(|profile| profile.definition.settings.as_deref()),
                session_id: options.session_id,
                append_system_prompt_file: options.append_system_prompt_file,
            },
        ) {
            Ok((_, AgentStartResult::Unchanged)) => {}
            Ok((_, AgentStartResult::Spawned(started))) => {
                started
                    .terminal_id
                    .as_str()
                    .clone_into(&mut target_terminal_id);
                spawned = Some(started);
            }
            Ok((
                _,
                AgentStartResult::NotReadyLive {
                    started,
                    code,
                    message,
                },
            )) => {
                let err = HerdrControlError::Api {
                    code,
                    message,
                    raw: String::new(),
                };
                let reason = start_not_ready_reason(
                    &err,
                    &["agent_not_ready", "agent_blocked", "timeout"],
                )
                .unwrap_or_else(|| {
                    format!(
                        "{}terminal {} did not reach a ready prompt; inspect session before relaunch",
                        super::recovery::AGENT_START_NOT_READY_PREFIX,
                        started.terminal_id
                    )
                });
                return Ok(StartAgentOutcome::NotReadyLive { started, reason });
            }
            Err(err) => {
                if let Some(reason) =
                    start_not_ready_reason(&err, &["agent_not_ready", "agent_blocked", "timeout"])
                {
                    return Ok(StartAgentOutcome::NotReady(reason));
                }
                return Err(error(err));
            }
        }
    }
    let snapshot = herdr_port.snapshot().map_err(error)?;
    let Some(observed) = self::session(&snapshot, &target_terminal_id) else {
        return Err(error("agent start has no observable session"));
    };
    if profile.is_some() && observed.agent.as_deref() != Some(kind) {
        return Err(error("profile harness start could not be verified"));
    }
    if !["idle", "done"].contains(&observed.status.as_str()) {
        return Err(error("session is not ready for a controlled prompt"));
    }
    Ok(StartAgentOutcome::Ready {
        session: observed,
        spawned,
    })
}

fn workspace_owned_by_other_work(
    state: &agent_supervisor_store::store::MachineState,
    work_id: &str,
    terminal_id: &str,
    workspace: &WorkspaceLaunch,
) -> bool {
    if state
        .planning()
        .session_cleanups
        .get(terminal_id)
        .is_some_and(|existing| existing.work_id != work_id)
    {
        return true;
    }
    state.planning().session_cleanups.values().any(|prior| {
        !prior.closed
            && prior.work_id != work_id
            && prior.launch.as_ref().is_some_and(|prior_launch| {
                prior_launch.workspace == workspace.workspace
                    || prior_launch.root_pane == workspace.root_pane
            })
    })
}

pub(super) fn record_launch(
    state: &mut agent_supervisor_store::store::MachineState,
    candidate: &Candidate,
    session: &Session,
    launch: super::workflow::Launch,
    workspace_launch: Option<WorkspaceLaunch>,
    runtime: HerdrRuntime,
) -> super::workflow::LaunchPrompt {
    let verified_launch = workspace_launch
        .filter(|workspace| {
            !workspace_owned_by_other_work(
                state,
                &candidate.work_id,
                &session.terminal_id,
                workspace,
            )
        })
        .or_else(|| {
            state
                .planning()
                .session_cleanups
                .values()
                .find_map(|prior| {
                    let launch = prior.launch.as_ref()?;
                    (!prior.closed
                        && prior.work_id == candidate.work_id
                        && launch.root_pane.as_str() == session.pane_id)
                        .then(|| launch.clone())
                })
        });
    let record = state
        .planning_mut()
        .session_cleanups
        .entry(session.terminal_id.clone())
        .or_insert_with(|| {
            agent_supervisor_store::cleanup::SessionCleanup::new(
                candidate.work_id.clone(),
                verified_launch.clone(),
            )
        });
    if record.work_id == candidate.work_id {
        record.retained = None;
        if record.launch.is_none() {
            record.launch = verified_launch;
            record.legacy_recovery_blocked = record.launch.is_none();
        }
    }
    let (execution, prompt) = launch.into_execution(candidate, &session.terminal_id, runtime);
    state
        .planning_mut()
        .executions
        .insert(candidate.work_id.clone(), execution);
    prompt
}

pub(super) enum SubmitReadiness {
    Ready(Session),
    Skip,
    Mismatch(String),
}

#[expect(
    clippy::too_many_arguments,
    reason = "submit readiness checks unverified submissions and optional pull request checkout revision"
)]
pub(super) fn verify_ready_for_submit(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    state: &agent_supervisor_store::store::MachineState,
    candidate: &Candidate,
    session: Session,
    forge: Forge,
    repo: &str,
    branch: &str,
    expected_head: Option<&agent_supervisor_domain::CommitSha>,
) -> SubmitReadiness {
    if super::recovery::has_unverified_submission(state, candidate, &session.terminal_id)
        && !candidate.resume_authorized
    {
        return SubmitReadiness::Skip;
    }
    match expected_head {
        Some(head) => match super::ci::verify_local_checkout(
            herdr_port, git_port, &session, forge, repo, branch, head,
        ) {
            super::ci::LocalCheckoutCheck::Verified(verified) => SubmitReadiness::Ready(verified),
            super::ci::LocalCheckoutCheck::TransientSkip => SubmitReadiness::Skip,
            super::ci::LocalCheckoutCheck::Mismatch(reason) => SubmitReadiness::Mismatch(reason),
        },
        None => SubmitReadiness::Ready(session),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::{BTreeSet, VecDeque},
        path::Path,
    };

    use agent_supervisor_domain::HerdrId;
    use agent_supervisor_process::herdr::{
        AgentStartRequest, DispatchSnapshot, HerdrControlError, HerdrControlPort, PreparedWorktree,
        WorktreeCreateOutcome, WorktreeTarget,
    };

    use super::start_agent_with_unique_name;
    use crate::naming::MAX_AGENT_NAME_START_ATTEMPTS;

    struct RetryTestHerdr {
        start_results: RefCell<VecDeque<Result<(), HerdrControlError>>>,
        started_names: RefCell<Vec<String>>,
    }

    impl HerdrControlPort for RetryTestHerdr {
        fn snapshot(&self) -> Result<DispatchSnapshot, HerdrControlError> {
            Err(HerdrControlError::CommandFailed {
                detail: "unused".to_owned(),
            })
        }
        fn create_worktree(
            &self,
            _cwd: &Path,
            _branch: &str,
            _label: &str,
            _base: Option<&str>,
        ) -> Result<WorktreeCreateOutcome, HerdrControlError> {
            Err(HerdrControlError::CommandFailed {
                detail: "unused".to_owned(),
            })
        }
        fn open_worktree(
            &self,
            _cwd: &Path,
            _target: WorktreeTarget<'_>,
            _label: &str,
        ) -> Result<PreparedWorktree, HerdrControlError> {
            Err(HerdrControlError::CommandFailed {
                detail: "unused".to_owned(),
            })
        }
        fn remove_worktree(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn close_workspace(&self, _workspace: &HerdrId) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn start_agent(&self, request: &AgentStartRequest<'_>) -> Result<(), HerdrControlError> {
            self.started_names
                .borrow_mut()
                .push(request.name.to_owned());
            self.start_results
                .borrow_mut()
                .pop_front()
                .unwrap_or(Ok(()))
        }
        fn prompt_agent(&self, _pane_id: &str, _prompt: &str) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn send_keys(&self, _pane_id: &str, _keys: &[&str]) -> Result<(), HerdrControlError> {
            Ok(())
        }
        fn focus_pane(&self, _pane_id: &str) -> Result<(), HerdrControlError> {
            Ok(())
        }
    }

    #[test]
    fn start_agent_with_unique_name_exhausts_retries_and_skips_codeless_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut results = VecDeque::new();
        for attempt in 1..=MAX_AGENT_NAME_START_ATTEMPTS {
            results.push_back(Err(HerdrControlError::from_cli_error(format!(
                r#"herdr rejected operation: {{"error":{{"code":"agent_name_taken","message":"attempt {attempt}"}}}}"#
            ))));
        }
        let herdr = RetryTestHerdr {
            start_results: RefCell::new(results),
            started_names: RefCell::new(Vec::new()),
        };
        let template = AgentStartRequest {
            name: "",
            kind: "codex",
            pane_id: "w1:p1",
            model: None,
            settings: None,
            session_id: None,
            append_system_prompt_file: None,
        };
        let err =
            start_agent_with_unique_name(&herdr, "acme/service#42", &BTreeSet::new(), template)
                .err()
                .ok_or("expected retry exhaustion error")?;
        assert_eq!(
            herdr.started_names.borrow().len(),
            MAX_AGENT_NAME_START_ATTEMPTS
        );
        assert_eq!(
            err,
            HerdrControlError::Api {
                code: "agent_name_taken".to_owned(),
                message: Some(format!("attempt {MAX_AGENT_NAME_START_ATTEMPTS}")),
                raw: format!(
                    r#"herdr rejected operation: {{"error":{{"code":"agent_name_taken","message":"attempt {MAX_AGENT_NAME_START_ATTEMPTS}"}}}}"#
                ),
            }
        );

        let codeless_raw =
            "  herdr rejected operation: {\"error\":{\"message\":\"agent_name_taken\"}}".to_owned();
        let no_retry = RetryTestHerdr {
            start_results: RefCell::new(VecDeque::from([Err(HerdrControlError::from_cli_error(
                codeless_raw.clone(),
            ))])),
            started_names: RefCell::new(Vec::new()),
        };
        let err =
            start_agent_with_unique_name(&no_retry, "acme/service#42", &BTreeSet::new(), template)
                .err()
                .ok_or("expected codeless json error")?;
        assert_eq!(no_retry.started_names.borrow().len(), 1);
        assert_eq!(
            err,
            HerdrControlError::CommandFailed {
                detail: codeless_raw
            }
        );
        Ok(())
    }
}
