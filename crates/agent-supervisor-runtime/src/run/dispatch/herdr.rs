use std::path::{Path, PathBuf};

use agent_supervisor_config::ResolvedProfile;
use agent_supervisor_domain::{Forge, HerdrId, sha256};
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

fn prepared_session(
    herdr: &dyn HerdrControlPort,
    git: &dyn GitDispatchPort,
    prepared: &PreparedWorktree,
    candidate: &Candidate,
    forge: Forge,
    branch: &str,
) -> Result<(Session, Option<PathBuf>), RunError> {
    let snapshot = herdr.snapshot().map_err(error)?;
    let session = find(git, &snapshot, candidate, forge, branch)?
        .filter(|session| prepared.root_pane_id.as_deref() == Some(session.pane_id.as_str()))
        .ok_or_else(|| error("prepared worktree has no observable session"))?;
    let checkout = snapshot
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id.as_deref() == Some(prepared.workspace_id.as_str()))
        .and_then(|workspace| workspace.checkout_path.as_deref())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute());
    Ok((session, checkout))
}

pub fn workspace_label(work_id: &str) -> &str {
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
        .unwrap_or("work")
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

#[expect(
    clippy::too_many_arguments,
    reason = "session preparation joins Herdr/Git ports, launch target, checkout and state"
)]
pub(super) fn prepare_session(
    herdr_port: &dyn HerdrControlPort,
    git_port: &dyn GitDispatchPort,
    candidate: &Candidate,
    batch: &WakeupBatch,
    launch: &super::workflow::Launch,
    existing: Option<Session>,
    forge: Forge,
    cwd: &Path,
    state: &agent_supervisor_store::store::MachineState,
) -> Result<(Session, Option<WorkspaceLaunch>), RunError> {
    if let Some(session) = existing {
        return start_agent(
            herdr_port,
            candidate,
            batch,
            &session,
            launch.profile.as_ref(),
        )
        .map(|session| (session, None));
    }
    let open = git_port
        .worktree_exists(cwd, &launch.branch)
        .unwrap_or(true);
    let base = super::ci::pull_request(batch, state)
        .map(|pr| pr.head_sha().as_str())
        .filter(|_| !open);
    let prepared = herdr_port
        .prepare_worktree(
            open,
            cwd,
            &launch.branch,
            workspace_label(&candidate.work_id),
            base,
        )
        .map_err(error)?;
    let session = prepared_session(
        herdr_port,
        git_port,
        &prepared,
        candidate,
        forge,
        &launch.branch,
    )
    .and_then(|(session, checkout)| {
        super::recovery::verify_session_profile(
            state,
            candidate,
            Some(&session),
            launch.profile.as_ref(),
        )?;
        let session = start_agent(
            herdr_port,
            candidate,
            batch,
            &session,
            launch.profile.as_ref(),
        )?;
        let created = candidate
            .repository
            .as_ref()
            .filter(|_| !prepared.already_open)
            .and_then(|repository| {
                Some(WorkspaceLaunch {
                    workspace: prepared.workspace_id.clone(),
                    root_pane: HerdrId::parse(&session.pane_id).ok()?,
                    checkout: checkout?,
                    legacy_agent_name: None,
                    repository: repository.clone(),
                    forge,
                    branch: launch.branch.clone(),
                })
            });
        Ok((session, created))
    });
    if !prepared.created_checkout {
        return session;
    }
    session.map_err(
        |failure| match herdr_port.remove_worktree(&prepared.workspace_id) {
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
    reason = "binds the dispatch intent to the pre-launch topology and resulting terminal"
)]
pub(super) fn record_launch(
    lock: &agent_supervisor_store::store::RunLock,
    state: &mut agent_supervisor_store::store::MachineState,
    candidate: &Candidate,
    batch: &WakeupBatch,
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
        if record.launch.is_none() {
            record.legacy_recovery_blocked = true;
        }
    }
    let (execution, prompt) =
        launch.into_execution(candidate, batch, &session.terminal_id, lock.paths().root());
    state
        .planning_mut()
        .executions
        .insert(candidate.work_id.clone(), execution);
    prompt
}

#[expect(
    clippy::too_many_arguments,
    reason = "submit readiness checks unverified submissions and optional CI checkout revision"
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
    ci: Option<&super::ci::CiFixContext>,
) -> Option<Session> {
    if super::recovery::has_unverified_submission(state, candidate, &session.terminal_id)
        && !candidate.resume_authorized
    {
        return None;
    }
    match ci {
        Some(ci_fix) => super::ci::verify_local_checkout(
            herdr_port,
            git_port,
            &session,
            forge,
            repo,
            branch,
            &ci_fix.expected_head,
        ),
        None => Some(session),
    }
}
