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

use std::path::Path;

use agent_supervisor_config::ResolvedProfile;
use agent_supervisor_domain::{Forge, sha256};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{AgentStartRequest, DispatchSession, DispatchSnapshot, HerdrControlPort},
    route::Agent,
};
use agent_supervisor_store::cleanup::WorkspaceLaunch;

use super::{Session, error};
use crate::run::{RunError, WakeupBatch};

pub(super) fn to_session(session: DispatchSession) -> Session {
    Session {
        terminal_id: session.terminal_id,
        pane_id: session.pane_id,
        agent: session.agent,
        status: session.status,
        state_change_seq: session.state_change_seq,
        completion_seq: session.completion_seq,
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

fn short_work_label(work_id: &str) -> Option<&str> {
    work_id
        .strip_prefix("pr:github:")
        .or_else(|| work_id.strip_prefix("pr:bitbucket:"))
        .unwrap_or(work_id)
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|label| {
            !label.is_empty() && !label.starts_with('-') && !label.contains(char::is_control)
        })
}

pub(super) fn workspace_label(work_id: &str) -> &str {
    let Some(short) = short_work_label(work_id) else {
        return "work";
    };
    if let Some(hash) = short.rfind('#')
        && let Some(item) = short.get(hash..)
        && let Some(number) = item.strip_prefix('#')
    {
        if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
            return item;
        }
        if number.is_empty() {
            return "work";
        }
    }
    short
}

pub(crate) fn agent_name(decision_id: &str) -> String {
    use std::fmt::Write as _;

    let mut name = String::from("work-bot-");
    for byte in sha256(decision_id.as_bytes()).iter().take(11) {
        let _ = write!(name, "{byte:02x}");
    }
    name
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
    Ready(Session),
    NotReady(String),
}

pub(super) fn start_agent(
    herdr_port: &dyn HerdrControlPort,
    candidate: &Candidate,
    batch: &WakeupBatch,
    session: &Session,
    profile: Option<&ResolvedProfile>,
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
    if session.agent.is_none() {
        let name = agent_name(&candidate.id);
        if let Err(err) = herdr_port.start_agent(&AgentStartRequest {
            name: &name,
            kind,
            pane_id: &session.pane_id,
            model: profile.and_then(|profile| profile.definition.model.as_deref()),
            settings: profile.and_then(|profile| profile.definition.settings.as_deref()),
            session_id: options.session_id,
            append_system_prompt_file: options.append_system_prompt_file,
        }) {
            if let Some(reason) =
                start_not_ready_reason(&err, &["agent_not_ready", "agent_blocked", "timeout"])
            {
                return Ok(StartAgentOutcome::NotReady(reason));
            }
            return Err(error(err));
        }
    }
    let snapshot = herdr_port.snapshot().map_err(error)?;
    let Some(observed) = self::session(&snapshot, &session.terminal_id) else {
        return Err(error("agent start has no observable session"));
    };
    if profile.is_some() && observed.agent.as_deref() != Some(kind) {
        return Err(error("profile harness start could not be verified"));
    }
    if !["idle", "done"].contains(&observed.status.as_str()) {
        return Err(error("session is not ready for a controlled prompt"));
    }
    Ok(StartAgentOutcome::Ready(observed))
}

pub(super) fn record_launch(
    state: &mut agent_supervisor_store::store::MachineState,
    candidate: &Candidate,
    snapshot: &DispatchSnapshot,
    session: &Session,
    launch: super::workflow::Launch,
    created_workspace: Option<WorkspaceLaunch>,
) -> super::workflow::LaunchPrompt {
    if let Some(workspace) = created_workspace.filter(|workspace| {
        !snapshot
            .workspaces
            .iter()
            .any(|existing| existing.workspace_id.as_deref() == Some(workspace.workspace.as_str()))
    }) {
        let cleanup = agent_supervisor_store::cleanup::SessionCleanup::new(
            candidate.work_id.clone(),
            Some(workspace),
        );
        state
            .planning_mut()
            .session_cleanups
            .insert(session.terminal_id.clone(), cleanup);
    } else {
        let inherited_launch = state
            .planning()
            .session_cleanups
            .values()
            .find_map(|prior| {
                let launch = prior.launch.as_ref()?;
                (!prior.closed
                    && prior.work_id == candidate.work_id
                    && launch.root_pane.as_str() == session.pane_id)
                    .then(|| launch.clone())
            });
        let record = state
            .planning_mut()
            .session_cleanups
            .entry(session.terminal_id.clone())
            .or_insert_with(|| {
                agent_supervisor_store::cleanup::SessionCleanup::new(
                    candidate.work_id.clone(),
                    inherited_launch.clone(),
                )
            });
        record.retained = None;
        if record.launch.is_none() {
            record.launch = inherited_launch;
            if record.launch.is_none() {
                record.legacy_recovery_blocked = true;
            }
        }
    }
    let (execution, prompt) = launch.into_execution(candidate, &session.terminal_id);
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
