use agent_supervisor_planning::Candidate;
use agent_supervisor_process::herdr::HerdrId;
use agent_supervisor_store::sha256;
use serde_json::Value;

use super::{DispatchCommand, Session, command::args, error};
use crate::run::RunError;

pub(super) fn prepared_workspace(created: &Value, open: bool) -> Result<HerdrId, RunError> {
    let expected = if open {
        "worktree_opened"
    } else {
        "worktree_created"
    };
    if created.pointer("/result/type").and_then(Value::as_str) != Some(expected) {
        return Err(error("missing confirmation of a new Herdr workspace"));
    }
    created
        .pointer("/result/workspace/workspace_id")
        .and_then(Value::as_str)
        .filter(|id| !id.starts_with('-'))
        .and_then(|id| HerdrId::parse(id).ok())
        .ok_or_else(|| error("missing or invalid created workspace ID"))
}

pub(super) fn worktree_exists(
    commands: &dyn DispatchCommand,
    cwd: &std::path::Path,
    branch: &str,
) -> Result<bool, RunError> {
    let output = commands.run(
        "git",
        &args(&[
            "-C",
            &cwd.to_string_lossy(),
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ]),
    )?;
    let listing = output
        .as_str()
        .filter(|listing| listing.starts_with("worktree ") && listing.ends_with("\0\0"))
        .ok_or_else(|| error("invalid Git worktree listing"))?;
    let expected = format!("branch refs/heads/{branch}");
    Ok(listing.split('\0').any(|field| field == expected))
}

pub(super) fn prepared_session(
    commands: &dyn DispatchCommand,
    created: &Value,
    candidate: &Candidate,
    branch: &str,
) -> Result<Session, RunError> {
    let pane = created
        .pointer("/result/root_pane/pane_id")
        .and_then(Value::as_str);
    find(commands, &snapshot(commands)?, candidate, branch)?
        .filter(|session| pane == Some(&session.pane_id))
        .ok_or_else(|| error("prepared worktree has no observable session"))
}

pub(super) fn remove_workspace(
    commands: &dyn DispatchCommand,
    workspace: &HerdrId,
) -> Result<(), RunError> {
    let response = commands.run(
        "herdr",
        &args(&["worktree", "remove", "--workspace", workspace.as_str()]),
    )?;
    if response.pointer("/result/type").and_then(Value::as_str) != Some("worktree_removed")
        || response
            .pointer("/result/workspace_id")
            .and_then(Value::as_str)
            != Some(workspace.as_str())
    {
        return Err(error("worktree removal was not confirmed"));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Listing(Value);

    impl DispatchCommand for Listing {
        fn run(&self, _: &str, _: &[String]) -> Result<Value, RunError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn worktree_detection_matches_exact_branch_fields() -> Result<(), RunError> {
        let listing = Listing(json!(
            "worktree /tmp/checkout\0HEAD abc\0branch refs/heads/task-long\0\0worktree /tmp/line\nbreak\0HEAD def\0branch refs/heads/task\0\0worktree /tmp/detached\0HEAD abc\0detached\0\0"
        ));
        let cwd = std::path::Path::new("/tmp/checkout");
        assert!(worktree_exists(&listing, cwd, "task")?);
        assert!(worktree_exists(&listing, cwd, "task-long")?);
        assert!(!worktree_exists(&listing, cwd, "tas")?);
        assert!(!worktree_exists(&listing, cwd, "detached")?);
        for invalid in [Value::Null, json!(""), json!("worktree /tmp/checkout")] {
            assert!(worktree_exists(&Listing(invalid), cwd, "task").is_err());
        }
        Ok(())
    }
}
