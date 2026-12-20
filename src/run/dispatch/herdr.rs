use serde_json::Value;

use super::{DispatchCommand, Session, command::args, error};
use crate::{plan::Candidate, run::RunError};

pub(super) fn snapshot(commands: &dyn DispatchCommand) -> Result<Value, RunError> {
    let value = commands.run("herdr", &args(&["api", "snapshot"]))?;
    let snapshot = value
        .pointer("/result/snapshot")
        .ok_or_else(|| error("missing Herdr snapshot"))?;
    if snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .is_none()
        || snapshot.get("panes").and_then(Value::as_array).is_none()
        || snapshot.get("agents").and_then(Value::as_array).is_none()
    {
        return Err(error("incomplete Herdr snapshot"));
    }
    Ok(snapshot.clone())
}

pub(super) fn session(snapshot: &Value, terminal: &str) -> Option<Session> {
    let agent = snapshot
        .get("agents")?
        .as_array()?
        .iter()
        .find(|agent| agent.get("terminal_id").and_then(Value::as_str) == Some(terminal))?;
    Some(Session {
        terminal_id: terminal.to_owned(),
        pane_id: agent.get("pane_id")?.as_str()?.to_owned(),
        agent: agent
            .get("agent")
            .and_then(Value::as_str)
            .map(str::to_owned),
        status: agent.get("agent_status")?.as_str()?.to_owned(),
        state_change_seq: agent
            .get("state_change_seq")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        completion_seq: agent.get("completion_seq").and_then(Value::as_u64),
    })
}

pub(super) fn find(
    commands: &dyn DispatchCommand,
    snapshot: &Value,
    candidate: &Candidate,
    branch: &str,
) -> Result<Option<Session>, RunError> {
    let repo = candidate
        .repository
        .as_ref()
        .ok_or_else(|| error("missing repository"))?;
    let mut matches = Vec::new();
    for workspace in snapshot
        .get("workspaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(path) = workspace
            .pointer("/worktree/checkout_path")
            .and_then(Value::as_str)
        else {
            continue;
        };
        let current = commands.run("git", &args(&["-C", path, "branch", "--show-current"]))?;
        let current = current
            .as_str()
            .ok_or_else(|| error("invalid Git branch"))?;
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
        if !repository_matches(commands, path, repo.as_str())? {
            continue;
        }
        let workspace_id = workspace.get("workspace_id").and_then(Value::as_str);
        for pane in snapshot
            .get("panes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|pane| pane.get("workspace_id").and_then(Value::as_str) == workspace_id)
        {
            let terminal = pane
                .get("terminal_id")
                .and_then(Value::as_str)
                .ok_or_else(|| error("missing terminal ID"))?;
            if let Some(session) = session(snapshot, terminal) {
                matches.push(session);
            } else {
                matches.push(Session {
                    terminal_id: terminal.to_owned(),
                    pane_id: pane
                        .get("pane_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| error("missing pane ID"))?
                        .to_owned(),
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

pub(super) fn repository_matches(
    commands: &dyn DispatchCommand,
    path: &str,
    repository: &str,
) -> Result<bool, RunError> {
    let remote = commands.run(
        "git",
        &args(&[
            "-C",
            path,
            "config",
            "--local",
            "--get",
            "remote.origin.url",
        ]),
    )?;
    let remote = remote.as_str().ok_or_else(|| error("invalid Git remote"))?;
    let remote = remote
        .strip_prefix("git@github.com:")
        .or_else(|| remote.strip_prefix("https://github.com/"))
        .or_else(|| remote.strip_prefix("ssh://git@github.com/"));
    Ok(remote.map(|remote| remote.strip_suffix(".git").unwrap_or(remote)) == Some(repository))
}
