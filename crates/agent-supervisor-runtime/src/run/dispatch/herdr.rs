use std::path::Path;

use agent_supervisor_config::ResolvedProfile;
use agent_supervisor_domain::sha256;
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

pub(super) fn terminal_checkout(
    snapshot: &DispatchSnapshot,
    expected: &Session,
) -> Option<VerifiedTerminal> {
    let mut agents = snapshot
        .agents
        .iter()
        .filter(|agent| agent.terminal_id == expected.terminal_id);
    let observed = agents.next()?;
    if agents.next().is_some()
        || observed.pane_id != expected.pane_id
        || !matches!(observed.status.as_str(), "idle" | "done")
    {
        return None;
    }
    let mut panes = snapshot
        .panes
        .iter()
        .filter(|pane| pane.terminal_id.as_deref() == Some(expected.terminal_id.as_str()));
    let pane = panes.next()?;
    if panes.next().is_some() || pane.pane_id.as_deref() != Some(expected.pane_id.as_str()) {
        return None;
    }
    let workspace_id = pane.workspace_id.as_deref().filter(|id| !id.is_empty())?;
    let mut workspaces = snapshot
        .workspaces
        .iter()
        .filter(|workspace| workspace.workspace_id.as_deref() == Some(workspace_id));
    let workspace = workspaces.next()?;
    if workspaces.next().is_some() {
        return None;
    }
    let checkout_path = workspace
        .checkout_path
        .as_deref()
        .filter(|path| !path.is_empty() && Path::new(path).is_absolute())?;
    Some(VerifiedTerminal {
        session: to_session(observed.clone()),
        checkout_path: checkout_path.to_owned(),
    })
}

pub(super) fn session(snapshot: &DispatchSnapshot, terminal: &str) -> Option<Session> {
    snapshot.session(terminal).map(to_session)
}

pub(super) fn prepared_session(
    herdr: &dyn HerdrControlPort,
    git: &dyn GitDispatchPort,
    prepared: &PreparedWorktree,
    candidate: &Candidate,
    branch: &str,
) -> Result<Session, RunError> {
    let snapshot = herdr.snapshot().map_err(error)?;
    find(git, &snapshot, candidate, branch)?
        .filter(|session| prepared.root_pane_id.as_deref() == Some(session.pane_id.as_str()))
        .ok_or_else(|| error("prepared worktree has no observable session"))
}

pub(super) fn workspace_label(work_id: &str) -> &str {
    work_id
        .strip_prefix("pr:github:")
        .unwrap_or(work_id)
        .rsplit('/')
        .next()
        .map(str::trim)
        .filter(|label| {
            !label.is_empty() && !label.starts_with('-') && !label.contains(char::is_control)
        })
        .unwrap_or("work")
}

pub(super) fn agent_name(decision_id: &str) -> String {
    use std::fmt::Write as _;

    let mut name = String::from("work-bot-");
    for byte in sha256(decision_id.as_bytes()).iter().take(11) {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

pub(super) fn find(
    git: &dyn GitDispatchPort,
    snapshot: &DispatchSnapshot,
    candidate: &Candidate,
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
        let issue = candidate.work_id.rsplit_once('#').map(|(_, number)| number);
        if current != branch
            && !(candidate.issue
                && issue.is_some_and(|number| {
                    current.starts_with(&format!("issue-{number}-"))
                        || current == format!("issue/{number}")
                        || current.starts_with(&format!("issue/{number}/"))
                }))
        {
            continue;
        }
        if !git.repository_matches(path, repo.as_str()).map_err(error)? {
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
