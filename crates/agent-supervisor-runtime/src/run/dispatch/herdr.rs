mod checkout;
mod prepare;
mod start;
pub(super) use checkout::sanitize_reason_value;
pub(super) use prepare::{WorkspacePreparation, prepare_workspace};
pub(super) use start::{VerifyStartOutcome, verify_and_start_session};

use std::path::{Path, PathBuf};

use agent_supervisor_config::ResolvedProfile;
use agent_supervisor_domain::{Forge, sha256};
use agent_supervisor_planning::Candidate;
use agent_supervisor_process::{
    git::GitDispatchPort,
    herdr::{
        AgentStartRequest, DispatchSession, DispatchSnapshot, HerdrControlPort, PreparedWorktree,
    },
    route::Agent,
};

use super::{Session, error};
use crate::run::{RunError, WakeupBatch};
use agent_supervisor_store::cleanup::WorkspaceLaunch;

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

pub(super) struct VerifiedTerminal {
    pub session: Session,
    pub checkout_path: String,
}

pub(super) enum TerminalCheckoutLookup {
    Ready(VerifiedTerminal),
    Busy,
    Unverifiable,
}

pub(super) fn terminal_checkout(
    snapshot: &DispatchSnapshot,
    expected: &Session,
) -> TerminalCheckoutLookup {
    let mut agents = snapshot
        .agents
        .iter()
        .filter(|agent| agent.terminal_id == expected.terminal_id);
    let session = match (expected.agent.is_some(), agents.next()) {
        (_, Some(observed)) => {
            if agents.next().is_some()
                || observed.pane_id != expected.pane_id
                || (expected.agent.is_none() && observed.agent.is_some())
            {
                return TerminalCheckoutLookup::Unverifiable;
            }
            if !matches!(observed.status.as_str(), "idle" | "done") {
                return TerminalCheckoutLookup::Busy;
            }
            to_session(observed.clone())
        }
        (true, None) => return TerminalCheckoutLookup::Unverifiable,
        (false, None) => expected.clone(),
    };
    let mut panes = snapshot
        .panes
        .iter()
        .filter(|pane| pane.terminal_id.as_deref() == Some(expected.terminal_id.as_str()));
    let Some(pane) = panes.next() else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    if panes.next().is_some() || pane.pane_id.as_deref() != Some(expected.pane_id.as_str()) {
        return TerminalCheckoutLookup::Unverifiable;
    }
    let Some(workspace_id) = pane.workspace_id.as_deref().filter(|id| !id.is_empty()) else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    let mut workspaces = snapshot
        .workspaces
        .iter()
        .filter(|workspace| workspace.workspace_id.as_deref() == Some(workspace_id));
    let Some(workspace) = workspaces.next() else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    if workspaces.next().is_some() {
        return TerminalCheckoutLookup::Unverifiable;
    }
    let Some(checkout_path) = workspace
        .checkout_path
        .as_deref()
        .filter(|path| !path.is_empty() && Path::new(path).is_absolute())
    else {
        return TerminalCheckoutLookup::Unverifiable;
    };
    TerminalCheckoutLookup::Ready(VerifiedTerminal {
        session,
        checkout_path: checkout_path.to_owned(),
    })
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

enum PreparedSessionLookup {
    Found {
        session: Session,
        checkout: Option<PathBuf>,
    },
    Missing {
        checkout: Option<PathBuf>,
    },
}

fn prepared_session(
    herdr: &dyn HerdrControlPort,
    git: &dyn GitDispatchPort,
    prepared: &PreparedWorktree,
    candidate: &Candidate,
    forge: Forge,
    branch: &str,
) -> Result<PreparedSessionLookup, RunError> {
    let snapshot = herdr.snapshot().map_err(error)?;
    let checkout = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id.as_deref() == Some(prepared.workspace_id.as_str()))
        .and_then(|workspace| workspace.checkout_path.as_deref())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    let Some(session) = find(git, &snapshot, candidate, forge, branch)?
        .filter(|session| prepared.root_pane_id.as_deref() == Some(session.pane_id.as_str()))
    else {
        return Ok(PreparedSessionLookup::Missing { checkout });
    };
    Ok(PreparedSessionLookup::Found { session, checkout })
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

pub fn workspace_label(work_id: &str) -> &str {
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

pub fn legacy_workspace_label(work_id: &str) -> &str {
    short_work_label(work_id).unwrap_or("work")
}

pub fn agent_name(decision_id: &str) -> String {
    use std::fmt::Write as _;

    let mut name = String::from("work-bot-");
    for byte in sha256(decision_id.as_bytes()).iter().take(11) {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

fn matches_work_branch(candidate: &Candidate, branch: &str, current: &str) -> bool {
    if current == branch {
        return true;
    }
    if !candidate.issue {
        return false;
    }
    if let Some((_, number)) = candidate.work_id.rsplit_once('#') {
        return current.starts_with(&format!("issue-{number}-"))
            || current == format!("issue/{number}")
            || current.starts_with(&format!("issue/{number}/"));
    }
    matches_linear_branch(current, &candidate.work_id)
}

fn matches_linear_branch(current: &str, work_id: &str) -> bool {
    if work_id.is_empty() || current.len() < work_id.len() {
        return false;
    }
    let Some((prefix, rest)) = current.split_at_checked(work_id.len()) else {
        return false;
    };
    prefix.eq_ignore_ascii_case(work_id)
        && (rest.is_empty() || rest.starts_with('-') || rest.starts_with('/'))
}

pub(super) fn find(
    git: &dyn GitDispatchPort,
    snapshot: &DispatchSnapshot,
    candidate: &Candidate,
    forge: Forge,
    branch: &str,
) -> Result<Option<Session>, RunError> {
    let repo = candidate
        .repository
        .as_ref()
        .ok_or_else(|| error("missing repository"))?;
    let mut matches = Vec::new();
    for workspace in &snapshot.workspaces {
        let Some(path) = workspace.checkout_path.as_deref() else {
            continue;
        };
        let current = git.current_branch(path).map_err(error)?;
        if !matches_work_branch(candidate, branch, &current) {
            continue;
        }
        if !git
            .repository_matches(path, forge, repo.as_str())
            .map_err(error)?
        {
            continue;
        }
        let workspace_id = workspace.workspace_id.as_deref();
        for pane in snapshot
            .panes
            .iter()
            .filter(|pane| pane.workspace_id.as_deref() == workspace_id)
        {
            let terminal = pane
                .terminal_id
                .as_deref()
                .ok_or_else(|| error("missing terminal ID"))?;
            if let Some(session) = session(snapshot, terminal) {
                matches.push(session);
            } else {
                matches.push(Session {
                    terminal_id: terminal.to_owned(),
                    pane_id: pane
                        .pane_id
                        .clone()
                        .ok_or_else(|| error("missing pane ID"))?,
                    agent: None,
                    status: "idle".to_owned(),
                    state_change_seq: 0,
                    completion_seq: None,
                });
            }
        }
    }
    if matches.len() > 1 {
        return Err(error(
            "ambiguous existing Herdr session; human selection required",
        ));
    }
    Ok(matches.pop())
}

pub(super) fn start_agent(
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
        let name = agent_name(&candidate.id);
        herdr_port
            .start_agent(&AgentStartRequest {
                name: &name,
                kind,
                pane_id: &session.pane_id,
                model: profile.and_then(|profile| profile.definition.model.as_deref()),
                settings: profile.and_then(|profile| profile.definition.settings.as_deref()),
            })
            .map_err(error)?;
    }
    let snapshot = herdr_port.snapshot().map_err(error)?;
    let session = self::session(&snapshot, &session.terminal_id)
        .ok_or_else(|| error("agent start has no observable session"))?;
    if profile.is_some() && session.agent.as_deref() != Some(kind) {
        return Err(error("profile harness start could not be verified"));
    }
    if !matches!(session.status.as_str(), "idle" | "done") {
        return Err(error("session is not ready for a controlled prompt"));
    }
    Ok(session)
}

pub(super) fn record_launch(
    state: &mut agent_supervisor_store::store::MachineState,
    candidate: &Candidate,
    snapshot: &DispatchSnapshot,
    session: &Session,
    launch: super::workflow::Launch,
    created_workspace: Option<WorkspaceLaunch>,
) -> String {
    if let Some(workspace) = created_workspace.filter(|workspace| {
        !snapshot
            .workspaces
            .iter()
            .any(|existing| existing.workspace_id.as_deref() == Some(workspace.workspace.as_str()))
    }) {
        state.planning_mut().session_cleanups.insert(
            session.terminal_id.clone(),
            agent_supervisor_store::cleanup::SessionCleanup::new(
                candidate.work_id.clone(),
                Some(workspace),
            ),
        );
    } else {
        let record = state
            .planning_mut()
            .session_cleanups
            .entry(session.terminal_id.clone())
            .or_insert_with(|| {
                agent_supervisor_store::cleanup::SessionCleanup::new(
                    candidate.work_id.clone(),
                    None,
                )
            });
        record.retained = None;
        if record.launch.is_none() {
            record.legacy_recovery_blocked = true;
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
